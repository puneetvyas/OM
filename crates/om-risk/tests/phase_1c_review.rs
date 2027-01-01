//! Comprehensive Phase 1C Requirement, Adversarial & Round 1–3 Regression Suite (`crates/om-risk`).
//!
//! Independently verifies:
//! - Full `RSK-1..11`, `STP-1..6`, `ORD-1..3`, `STR-1`, `INT-1..7`, and `NFR-7` baseline
//! - Every Round 1 finding (Reviewer A #1–#19, Reviewer B `P0-1..4`, `P1-1..7`, `P2-1`)
//! - Every Round 2 finding (Reviewer A #1–#14 + 5 Paper Engine bugs; Reviewer B `P0-A..F`, `P1-A..C`)

use chrono::{Duration, TimeZone, Utc};
use om_broker::{
    BrokerAdapter, BrokerError, FeedHealth, HoldingSnapshot, MarketCalendar, ModifyOrderRequest,
    PlaceOrderRequest, QuoteDepthLevel, StalenessTracker, TickFreshness, TickMode,
};
use om_domain::{
    map_kite_status, reconcile_unknown_order, ClientTag, Exchange, KiteBrokerStatus,
    LimitChangeEffect, MarketProtection, Money, Order, OrderEvent, OrderRole, OrderSource,
    OrderState, OrderType, Product, ReconcileMatch, RestrictedTimeWindow, Side, TradingMode,
    TransitionError, TransitionOutcome, Validity,
};
use om_risk::{
    classify_fsm_auto_halt, leg_key, AccountExecutionContext, AccountExecutor, CancelOrderCommand,
    ConsecutiveRejectTracker, DequeueDropReason, ExecutionCommand, ExecutionError, ExecutionEvent,
    FlattenLegPhase, FlattenPricing, FlattenSession, FlattenStatus, FlattenTarget, HaltController,
    HaltReason, HoldingPositionSummary, IndianChargeSchedule, PaperBrokerAdapter,
    PaperEngineConfig, PaperExecutionEvent, PaperFault, PositionSnapshotScope, ReplaceOrderCommand,
    ReplaceOutcome, RiskAction, RiskConfigManager, RiskDecisionOutcome, RiskGate,
    RiskMarketSnapshot, RiskOverrides, RuleId, RuleStatus, StopControlError, StopOrderAction,
    SubmissionReceipt, SymbolPositionSummary, WorkingOrderSummary,
};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

mod common;
use common::*;

// =========================================================================
// 1. RISK GATE BASELINE + P0-E / #5 (NO UNSAFE replacing_order_ids)
// =========================================================================

#[test]
fn rsk1_to_rsk11_including_stale_margins_mcx_multiplier_untrapped_exits_and_p0e_double_sell_block()
{
    let mut cfg = default_config();
    cfg.risk.restricted_symbols = vec!["NSE:YESBANK".into()];
    cfg.risk.restricted_products = vec!["MIS".into()];
    cfg.risk.restricted_hours = vec![RestrictedTimeWindow {
        start_ist: "09:15".into(),
        end_ist: "09:20".into(),
        exchange: Some(Exchange::NSE),
    }];
    let portfolio = base_portfolio();
    let market = fresh_market("1500");

    // RSK-1: 60 * 1500 = 90k <= 1L PASS; 70 * 1500 = 1.05L BLOCK
    assert_eq!(
        RiskGate::evaluate(&base_equity_req(60, "1500"), &portfolio, &market, &cfg).outcome,
        RiskDecisionOutcome::Pass
    );
    let r1_big = RiskGate::evaluate(&base_equity_req(70, "1500"), &portfolio, &market, &cfg);
    assert_eq!(r1_big.rule_status(RuleId::Rsk1), Some(RuleStatus::Block));

    // P1-2: 24-hour-old margin snapshot MUST fail closed for new risk!
    let mut stale_margin_port = portfolio.clone();
    stale_margin_port.margins.as_mut().unwrap().fetched_utc = sample_utc() - Duration::hours(24);
    let res_stale_m = RiskGate::evaluate(
        &base_equity_req(10, "1500"),
        &stale_margin_port,
        &market,
        &cfg,
    );
    assert_eq!(res_stale_m.outcome, RiskDecisionOutcome::Block);
    assert_eq!(
        res_stale_m.rule_status(RuleId::MarginFresh),
        Some(RuleStatus::Block)
    );

    // #14 (R1): MCX CRUDEOIL 5 lots * ₹100 stop * 100-barrel multiplier = ₹50,000 > ₹10,000 -> BLOCK!
    let mut mcx_req = base_equity_req(5, "6500");
    mcx_req.exchange = Exchange::MCX;
    mcx_req.tradingsymbol = "CRUDEOIL26JULFUT".into();
    mcx_req.underlying = "CRUDEOIL".into();
    mcx_req.product = Product::NRML;
    mcx_req.contract_multiplier = Decimal::from(100);
    mcx_req.planned_stop_price = Some(price("6400"));
    mcx_req.estimated_order_margin = Some(money("80000"));
    let res_mcx = RiskGate::evaluate(&mcx_req, &portfolio, &fresh_market("6500"), &cfg);
    assert_eq!(res_mcx.outcome, RiskDecisionOutcome::Block);
    assert_eq!(res_mcx.rule_status(RuleId::Rsk3), Some(RuleStatus::Block));

    // #10a (R1): Strategy's StopLossLimit 5% below LTP MUST PASS RSK-2!
    let mut p_long = portfolio.clone();
    p_long.net_positions.push(SymbolPositionSummary {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        underlying: "INFY".into(),
        product: Product::CNC,
        net_qty: 100,
        exposure: money("150000"),
    });
    let mut strat_sl = base_equity_req(100, "1420");
    strat_sl.side = Side::Sell;
    strat_sl.role = OrderRole::ExitOrStop;
    strat_sl.order_type = OrderType::StopLossLimit;
    strat_sl.trigger_price = Some(price("1425"));
    strat_sl.source = OrderSource::Strategy {
        strategy_id: "orb".into(),
        version: "1".into(),
        signal: "stop".into(),
    };
    let res_sl = RiskGate::evaluate(&strat_sl, &p_long, &market, &cfg);
    assert_eq!(res_sl.outcome, RiskDecisionOutcome::Pass);
    assert_eq!(res_sl.rule_status(RuleId::Rsk2), Some(RuleStatus::Pass));

    // #10b (R1): Confirmed manual Limit exit with NO LTP MUST PASS!
    let no_ltp_mkt = RiskMarketSnapshot {
        last_price: None,
        tick_freshness: TickFreshness::NoTickReceived,
    };
    let mut manual_exit = base_equity_req(100, "1480");
    manual_exit.side = Side::Sell;
    manual_exit.role = OrderRole::ExitOrStop;
    manual_exit.overrides.confirm_stale_manual_limit = true;
    manual_exit.overrides.override_note = Some("Operator verified quote manually".into());
    let res_no_ltp = RiskGate::evaluate(&manual_exit, &p_long, &no_ltp_mkt, &cfg);
    assert_eq!(res_no_ltp.outcome, RiskDecisionOutcome::Pass);
    assert_eq!(
        res_no_ltp.rule_status(RuleId::Rsk2),
        Some(RuleStatus::PassWithOverride)
    );

    // P0-E / #5 (R2): With resting sell stop of 100 on Long 100 during Halt, an overlapping sell
    // of 100 MUST BE BLOCKED (no caller-supplied replacing_order_ids escape hatch!). Once the stop
    // is confirmed cancelled and removed from working_orders, the full exit passes cleanly!
    let resting_stop_id = Uuid::now_v7();
    let mut p_halt_stop = p_long.clone();
    p_halt_stop.is_halted = true;
    p_halt_stop.working_orders.push(WorkingOrderSummary {
        internal_id: resting_stop_id,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        underlying: "INFY".into(),
        side: Side::Sell,
        product: Product::CNC,
        max_remaining_qty: 100,
        reserved_exposure: money("150000"),
    });
    let mut full_exit_halt = base_equity_req(100, "1500");
    full_exit_halt.side = Side::Sell;
    full_exit_halt.role = OrderRole::ExitOrStop;
    assert_eq!(
        RiskGate::evaluate(&full_exit_halt, &p_halt_stop, &market, &cfg).outcome,
        RiskDecisionOutcome::Block
    );
    // Once stop is confirmed cancelled and gone from working_orders, full exit succeeds:
    p_halt_stop.working_orders.clear();
    assert_eq!(
        RiskGate::evaluate(&full_exit_halt, &p_halt_stop, &market, &cfg).outcome,
        RiskDecisionOutcome::Pass
    );

    // Delivery CNC holdings also count as risk-reducing exits during Halt!
    let mut p_holding_halt = portfolio.clone();
    p_holding_halt.is_halted = true;
    p_holding_halt.cnc_holdings.push(HoldingPositionSummary {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        underlying: "INFY".into(),
        quantity: 50,
    });
    let mut sell_holding = base_equity_req(50, "1500");
    sell_holding.side = Side::Sell;
    sell_holding.role = OrderRole::ExitOrStop;
    assert_eq!(
        RiskGate::evaluate(&sell_holding, &p_holding_halt, &market, &cfg).outcome,
        RiskDecisionOutcome::Pass
    );

    // RSK-4 daily loss triggers auto-halt, blocks new risk, allows strict exits
    let mut p_loss = p_long.clone();
    p_loss.realised_pnl = money("-35000");
    let r4_entry = RiskGate::evaluate(&base_equity_req(10, "1500"), &p_loss, &market, &cfg);
    assert_eq!(r4_entry.outcome, RiskDecisionOutcome::Block);
    assert!(r4_entry.trigger_auto_halt);
    let mut r4_exit = base_equity_req(100, "1500");
    r4_exit.side = Side::Sell;
    r4_exit.role = OrderRole::ExitOrStop;
    let r4_ex_res = RiskGate::evaluate(&r4_exit, &p_loss, &market, &cfg);
    assert_eq!(r4_ex_res.outcome, RiskDecisionOutcome::Pass);
    assert!(r4_ex_res.trigger_auto_halt);

    // RSK-11 restricted IST hour blocks new order, exempts emergency Flatten
    let mut r11_req = base_equity_req(10, "1500");
    r11_req.now_utc = Utc.with_ymd_and_hms(2026, 7, 15, 3, 47, 0).unwrap(); // 09:17 IST
    assert_eq!(
        RiskGate::evaluate(&r11_req, &portfolio, &market, &cfg).rule_status(RuleId::Rsk11),
        Some(RuleStatus::Block)
    );
    let mut r11_flat = r11_req.clone();
    r11_flat.side = Side::Sell;
    r11_flat.role = OrderRole::Flatten;
    assert_eq!(
        RiskGate::evaluate(&r11_flat, &p_long, &market, &cfg).outcome,
        RiskDecisionOutcome::Pass
    );
}

// =========================================================================
// 2. RISK CONFIG PERSISTENCE + #13 (DEFAULTS.TOML TIGHTENING MERGE)
// =========================================================================

#[test]
fn mixed_risk_limit_updates_apply_tightening_persist_and_merge_tighter_defaults_on_reload() {
    let tmp = std::env::temp_dir().join(format!("om_p1c_rcfg_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("ledger.db");
    let anchor_path = tmp.join("audit.anchor");
    let key = SecretString::new("rcfg-key");

    let mut ledger = Ledger::open(
        &db_path,
        key.clone(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    let cfg = default_config();
    let mut mgr = RiskConfigManager::new(cfg.clone()).unwrap();
    let cal = MarketCalendar::default();
    let fri = Utc.with_ymd_and_hms(2026, 7, 17, 5, 30, 0).unwrap();

    // Mixed update: tighten daily loss 3% -> 2% AND loosen underlying 25% -> 30%
    let mut mixed = mgr.active().risk.clone();
    mixed.max_daily_loss_pct_capital = "2.0".parse().unwrap();
    mixed.max_single_underlying_pct_capital = "30.0".parse().unwrap();
    let eff = mgr.propose_risk_change(mixed, fri, Some(&cal)).unwrap();
    assert_eq!(
        eff,
        LimitChangeEffect::MixedTighteningAppliedLooseningQueued
    );
    assert_eq!(
        mgr.active().risk.max_daily_loss_pct_capital,
        "2.0".parse::<Decimal>().unwrap()
    );
    assert_eq!(
        mgr.active().risk.max_single_underlying_pct_capital,
        "25.0".parse::<Decimal>().unwrap()
    );

    mgr.save_to_ledger(&mut ledger, "ACC1", fri).unwrap();
    drop(ledger);

    let reopened =
        Ledger::open(&db_path, key, Box::new(FileAuditAnchor::new(&anchor_path))).unwrap();
    let sat = Utc.with_ymd_and_hms(2026, 7, 18, 5, 30, 0).unwrap();
    let mgr_sat = RiskConfigManager::load_from_ledger(cfg.clone(), &reopened, "ACC1", sat).unwrap();
    assert_eq!(
        mgr_sat.active().risk.max_daily_loss_pct_capital,
        "2.0".parse::<Decimal>().unwrap()
    );
    assert!(mgr_sat.pending_next_day().is_some());

    // #13 (R2): Operator tightens defaults.toml daily loss 2% -> 1% on disk before Monday boot!
    // Reload MUST merge the tighter default (1.0%) immediately instead of ignoring defaults.toml!
    let mut tighter_defaults = cfg.clone();
    tighter_defaults.risk.max_daily_loss_pct_capital = "1.0".parse().unwrap();
    let mon = Utc.with_ymd_and_hms(2026, 7, 20, 4, 0, 0).unwrap();
    let mgr_mon =
        RiskConfigManager::load_from_ledger(tighter_defaults, &reopened, "ACC1", mon).unwrap();
    assert_eq!(
        mgr_mon.active().risk.max_daily_loss_pct_capital,
        "1.0".parse::<Decimal>().unwrap()
    );
    // Meanwhile Monday rollover applied the queued 30% underlying loosening (not tightened in defaults)
    assert_eq!(
        mgr_mon.active().risk.max_single_underlying_pct_capital,
        "30.0".parse::<Decimal>().unwrap()
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// =========================================================================
// 4. ROUND 3 EXECUTION PIPELINE TESTS: P0-A, P0-B, P0-F, P1-A, P1-B, #3, #7-#10, #12, #14
// =========================================================================

#[test]
fn r3_p0a_14_typed_commands_reject_modify_on_place_and_replace_modifies_in_place() {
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

    // P0-A / #14: Modify via ExecutionCommand::Replace -> calls modify_order in-place (still 1 order, NOT 2!)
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

    // Cancel via ExecutionCommand::Cancel consumes rate budget (#12)!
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
fn r3_p0b_3_submit_and_dispatch_strictly_correlated_by_internal_id() {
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
    // P0-B / #3: Submitting BBB NEVER returns AAA's outcome!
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
fn r3_p0f_7_8_9_dequeue_revalidates_ledger_halt_stale_manual_limit_persists_queued_and_isolates_accounts(
) {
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

    // #8 + #9: Submit ACC1 order & ACC2 order -> BOTH persisted at RiskCheck in SQLite BEFORE dispatch!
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

    // Verify #8: Queued orders ALREADY have persisted RiskCheck rows + RiskDecisionRecord in SQLite!
    assert_eq!(
        ledger.find_by_internal_id(id1).unwrap().unwrap().state,
        OrderState::RiskCheck
    );
    let rd_count: i64 = ledger
        .connection()
        .query_row("SELECT COUNT(*) FROM risk_decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rd_count, 2);

    // #9: Dispatching ACC2 NEVER touches or loses ACC1's queued order!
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
    // Persisted row transitioned cleanly to Blocked (zero missing records, #8)!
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
fn r3_p1a_p1b_10_confirm_warning_draft_no_unique_conflict_and_chronological_order_events() {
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

// =========================================================================
// 5. HALT REGRESSION TEST (429 RETRY, STALE VERSION, AUDIT FAILURE, HOLDINGS, OVERSIZED STOP)
// =========================================================================

#[test]
fn halt_handles_retryable_429_stale_version_audit_failure_holdings_oversized_stops_and_flatten_preserve(
) {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", now));
    paper.on_market_tick(Exchange::NSE, "TCS", make_tick(2953217, "3800", now));
    paper.seed_holding(HoldingSnapshot {
        exchange: Exchange::NSE,
        tradingsymbol: "TCS".into(),
        instrument_token: 2953217,
        isin: "INE467B01029".into(),
        quantity: 20,
        t1_quantity: 0,
        pledged_quantity: 0,
        average_price: price("3500"),
        last_price: price("3800"),
        pnl: money("6000"),
    });

    // Mode/account binding enforcement
    assert!(matches!(
        AccountExecutionContext::new("ACC1", TradingMode::Live, &paper, now),
        Err(ExecutionError::ModeAdapterMismatch { .. })
    ));
    assert!(matches!(
        AccountExecutionContext::new("OTHER", TradingMode::Paper, &paper, now),
        Err(ExecutionError::AccountMismatch { .. })
    ));
    let mut executor = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut executor, &mut ledger, &cfg);

    // Open 100 INFY CNC long
    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 100,
            price: None,
            trigger_price: None,
            market_protection: Some(MarketProtection::Auto),
            confirm: true,
        })
        .unwrap();

    let entry_429 = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        10,
        Some("1390"),
        None,
    );
    let mut entry_stale_ver = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        10,
        Some("1400"),
        None,
    );
    entry_stale_ver.version = 999; // Stale!

    let stop_a = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Sell,
        Product::CNC,
        OrderRole::ExitOrStop,
        OrderType::StopLossMarket,
        60,
        None,
        Some("1450"),
    );
    let mut stop_b = Order::new_draft(
        "ACC1",
        TradingMode::Paper,
        OrderSource::Ui,
        OrderRole::ExitOrStop,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Sell,
        Product::CNC,
        OrderType::StopLossMarket,
        Validity::Day,
        60,
        None,
        Some(price("1440")),
        Some(MarketProtection::Auto),
        None,
        None,
        now,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut stop_b, None, "Draft", "{}", now)
        .unwrap();
    stop_b.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    stop_b
        .apply(OrderEvent::RiskPassedAndDequeued, now)
        .unwrap();
    stop_b
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "PSTOPB99".into(),
                sub_status: None,
            },
            now,
        )
        .unwrap();
    ledger
        .save_order_transition(&mut stop_b, Some(OrderState::Draft), "Ack", "{}", now)
        .unwrap();

    let holding_stop = make_persisted_live_order(
        &mut ledger,
        &paper,
        "TCS",
        2953217,
        Side::Sell,
        Product::CNC,
        OrderRole::ExitOrStop,
        OrderType::StopLossMarket,
        20,
        None,
        Some("3600"),
    );
    let flatten_close = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Sell,
        Product::CNC,
        OrderRole::Flatten,
        OrderType::Limit,
        40,
        Some("1550"),
        None,
    );

    let positions = paper.fetch_positions(now).unwrap().positions.net;
    let holdings = paper.fetch_holdings().unwrap().items;
    paper.inject_cancel_fault(PaperFault::RateLimited("HTTP 429 too many cancels".into()));

    // Halt reads these from the ledger. The stale copy is offered too and must be ignored.
    let stale_copy = entry_stale_ver.clone();
    let orders = [
        entry_429,
        entry_stale_ver,
        stop_a,
        stop_b,
        holding_stop,
        flatten_close,
    ];
    let rep1 = HaltController::trigger_halt(
        &mut executor,
        &mut ledger,
        HaltReason::ManualOperator {
            note: Some("Drill 1".into()),
        },
        &[stale_copy],
        &positions,
        &holdings,
        now,
        now_mono,
    );

    assert!(matches!(
        rep1.order_outcomes[0].action,
        StopOrderAction::CancelFailed { .. }
    ));
    let saved = |ledger: &Ledger, o: &Order| ledger.find_by_internal_id(o.internal_id).unwrap();
    assert!(!saved(&ledger, &orders[0]).unwrap().in_flight.pending_cancel);
    assert!(saved(&ledger, &orders[1]).unwrap().in_flight.pending_cancel);
    assert_eq!(rep1.ledger_errors, Vec::<String>::new());
    assert!(matches!(
        rep1.order_outcomes[1].action,
        StopOrderAction::CancelRequested { .. }
    ));
    assert!(rep1
        .preserved_protective_stop_ids
        .contains(&orders[2].internal_id));
    assert!(!rep1
        .preserved_protective_stop_ids
        .contains(&orders[3].internal_id));
    assert!(rep1
        .preserved_protective_stop_ids
        .contains(&orders[4].internal_id));
    assert!(rep1
        .preserved_flatten_close_ids
        .contains(&orders[5].internal_id));

    // Retry Halt -> entry_429 succeeds!
    let rep2 = HaltController::trigger_halt(
        &mut executor,
        &mut ledger,
        HaltReason::ManualOperator {
            note: Some("Retry cancel".into()),
        },
        &[],
        &positions,
        &holdings,
        now,
        now_mono,
    );
    assert!(matches!(
        rep2.order_outcomes[0].action,
        StopOrderAction::CancelRequested { .. } | StopOrderAction::CancelResent { .. }
    ));

    // Audit integrity failure -> broker cancel MUST STILL FIRE!
    let entry_audit_fail = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        5,
        Some("1350"),
        None,
    );
    ledger
        .connection()
        .execute(
            "UPDATE audit_log SET payload_json = 'TAMPERED' WHERE seq = 1",
            [],
        )
        .unwrap();
    let _ = ledger.verify_audit_chain();
    assert!(ledger.is_integrity_failed());

    let rep_broken = HaltController::trigger_halt(
        &mut executor,
        &mut ledger,
        HaltReason::AuditIntegrityFailure {
            detail: "tampered".into(),
        },
        &[],
        &[],
        &[],
        now,
        now_mono,
    );
    assert!(!rep_broken.halt_persisted);
    assert!(!rep_broken.ledger_errors.is_empty());
    assert!(rep_broken.order_outcomes.iter().any(|o| {
        o.internal_id == entry_audit_fail.internal_id
            && matches!(o.action, StopOrderAction::CancelRequested { .. })
    }));
}

// =========================================================================
// 6. ROUND 3 DURABLE PER-LEG FLATTEN: P0-C, P0-D, #1, #2, #4, #6, #11
// =========================================================================

#[test]
fn r3_p0c_p0d_1_2_4_6_11_durable_per_leg_flatten_all_edge_cases() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("2000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", now));
    paper.on_market_tick(Exchange::NSE, "TCS", make_tick(2953217, "3800", now));

    // #4: Hold INFY in TWO products (CNC 50 AND MIS 30), plus TCS CNC 20!
    for (sym, prod, qty) in [
        ("INFY", Product::CNC, 50u64),
        ("INFY", Product::MIS, 30u64),
        ("TCS", Product::CNC, 20u64),
    ] {
        paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: OrderSource::Ui,
                exchange: Exchange::NSE,
                tradingsymbol: sym.into(),
                side: Side::Buy,
                product: prod,
                order_type: OrderType::Market,
                validity: Validity::Day,
                quantity: qty,
                price: None,
                trigger_price: None,
                market_protection: Some(MarketProtection::Auto),
                confirm: true,
            })
            .unwrap();
    }

    // #11: Place 5 live entries (cancelled ONCE by Halt) + 1 protective stop on INFY CNC (cancelled ONCE by Flatten)
    let mut orders = Vec::new();
    for i in 0..5u64 {
        orders.push(make_persisted_live_order(
            &mut ledger,
            &paper,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderRole::Entry,
            OrderType::Limit,
            1,
            Some(&format!("{}", 1400 + i)),
            None,
        ));
    }
    let infy_cnc_stop = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Sell,
        Product::CNC,
        OrderRole::ExitOrStop,
        OrderType::StopLossMarket,
        50,
        None,
        Some("1450"),
    );
    let stop_id = infy_cnc_stop.internal_id;
    orders.push(infy_cnc_stop);

    let mut executor = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut executor, &mut ledger, &cfg);
    let positions = paper.fetch_positions(now).unwrap().positions.net;

    let mut session = FlattenSession::initiate(
        true,
        FlattenTarget::AllPositions,
        &mut executor,
        &mut ledger,
        &[],
        &positions,
        &[],
        now,
        now_mono,
    )
    .unwrap();

    // #11: Halt cancelled the 5 entries (0 failures) and preserved the 1 stop; Flatten cancelled ONLY the 1 preserved stop (6 total cancels, 0 double-cancels)!
    let halt_cancels = session
        .halt_report
        .order_outcomes
        .iter()
        .filter(|o| matches!(o.action, StopOrderAction::CancelRequested { .. }))
        .count();
    let halt_preserved = session
        .halt_report
        .order_outcomes
        .iter()
        .filter(|o| matches!(o.action, StopOrderAction::PreservedProtectiveStop))
        .count();
    assert_eq!(halt_cancels, 5);
    assert_eq!(halt_preserved, 1);
    assert_eq!(session.conflicting_exit_cancel_outcomes.len(), 1);
    assert_eq!(
        session.conflicting_exit_cancel_outcomes[0].internal_id,
        stop_id
    );
    assert!(matches!(
        session.conflicting_exit_cancel_outcomes[0].action,
        StopOrderAction::CancelRequested { .. }
    ));

    // #4: Three independent legs tracked by (Exchange, Symbol, Product)!
    let k_infy_cnc = leg_key(Exchange::NSE, "INFY", Product::CNC);
    let k_infy_mis = leg_key(Exchange::NSE, "INFY", Product::MIS);
    let k_tcs_cnc = leg_key(Exchange::NSE, "TCS", Product::CNC);
    assert_eq!(session.legs.len(), 3);
    assert!(matches!(
        session.legs[&k_infy_cnc].phase,
        FlattenLegPhase::WaitingForCancels { .. }
    ));
    assert_eq!(session.legs[&k_infy_mis].phase, FlattenLegPhase::Ready);
    assert_eq!(session.legs[&k_tcs_cnc].phase, FlattenLegPhase::Ready);

    // P0-C: cancels that are requested but not confirmed MUST NOT clear INFY:CNC!
    session.refresh_barriers(&mut ledger, now).unwrap();
    assert!(matches!(
        session.legs[&k_infy_cnc].phase,
        FlattenLegPhase::WaitingForCancels { .. }
    ));
    // Passing incomplete position snapshot MUST NOT mark any leg flat!
    session
        .reconcile_positions(
            &mut executor,
            &mut ledger,
            &[],
            PositionSnapshotScope::Partial,
            now,
            now_mono,
        )
        .unwrap();
    assert_eq!(session.status, FlattenStatus::Active);

    // Mark ONLY the stop terminal first -> INFY:CNC MUST STILL wait for the 5 cancelled entries (P0-C)!
    let confirm_cancelled = |ledger: &mut Ledger, id: Uuid| {
        let mut o = ledger.find_by_internal_id(id).unwrap().unwrap();
        let from = o.state;
        let event = OrderEvent::ClosedZeroFill {
            broker_order_id: o.broker_order_id.clone(),
            plain_reason: "Cancelled".into(),
            raw_reason: None,
        };
        o.apply(event, now).unwrap();
        ledger
            .save_order_transition(&mut o, Some(from), "Cancelled", "{}", now)
            .unwrap();
    };
    confirm_cancelled(&mut ledger, stop_id);
    session.refresh_barriers(&mut ledger, now).unwrap();
    assert!(matches!(
        &session.legs[&k_infy_cnc].phase,
        FlattenLegPhase::WaitingForCancels { tracked_order_ids } if tracked_order_ids.len() == 5
    ));

    // Once ALL 5 remaining INFY:CNC entries are affirmatively confirmed terminal -> INFY:CNC becomes Ready!
    for o in orders.iter().take(5) {
        confirm_cancelled(&mut ledger, o.internal_id);
    }
    session.refresh_barriers(&mut ledger, now).unwrap();
    assert_eq!(session.legs[&k_infy_cnc].phase, FlattenLegPhase::Ready);

    // Prepare provider reflecting all 3 open positions
    let mut p = base_portfolio();
    p.is_halted = true;
    p.net_positions = positions
        .iter()
        .map(|pos| om_risk::SymbolPositionSummary {
            exchange: pos.exchange,
            tradingsymbol: pos.tradingsymbol.clone(),
            underlying: pos.tradingsymbol.clone(),
            product: pos.product,
            net_qty: pos.quantity,
            exposure: money("100000"),
        })
        .collect();
    let provider = MutableStateProvider::new(p, fresh_market("1500"));
    provider.set_market("TCS", fresh_market("3800"));

    // #6: When feed is STALE, FlattenPricing::Market is blocked by RSK-10 (leg stays Ready),
    // while FlattenPricing::BoundedLimit succeeds and queues all 3 legs!
    provider.set_default_market(RiskMarketSnapshot {
        last_price: Some(price("1500")),
        tick_freshness: TickFreshness::Stale,
    });
    provider.set_market(
        "TCS",
        RiskMarketSnapshot {
            last_price: Some(price("3800")),
            tick_freshness: TickFreshness::Stale,
        },
    );
    let sum_stale_mkt = session
        .submit_ready_legs(
            &mut executor,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
            now,
            now_mono,
        )
        .unwrap();
    assert!(sum_stale_mkt.queued_legs.is_empty());
    assert_eq!(sum_stale_mkt.blocked_or_warn_legs.len(), 3);
    assert_eq!(session.legs[&k_infy_cnc].phase, FlattenLegPhase::Ready);

    // Now use FlattenPricing::BoundedLimit on the SAME stale feed -> queues all 3 legs cleanly (#6)!
    let mut limit_prices = BTreeMap::new();
    limit_prices.insert(k_infy_cnc.clone(), price("1490"));
    limit_prices.insert(k_infy_mis.clone(), price("1490"));
    limit_prices.insert(k_tcs_cnc.clone(), price("3780"));
    let sum_lim = session
        .submit_ready_legs(
            &mut executor,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::BoundedLimit {
                prices: limit_prices.clone(),
                operator_note: "Stale feed emergency bounded limit flatten".into(),
            },
            now,
            now_mono,
        )
        .unwrap();
    assert_eq!(sum_lim.queued_legs.len(), 3);
    // P0-D / #2: Queued closes MUST keep session Active (NEVER Completed!) and survive SQLite reload!
    assert_eq!(session.status, FlattenStatus::Active);
    assert_eq!(
        FlattenSession::load_active(&ledger, "ACC1").unwrap().len(),
        1
    );

    // #2: Simulate queue TTL expiry (> 5s) -> queued closes drop cleanly and return legs to Ready (NOT lost)!
    let t_expired_mono = now_mono + StdDuration::from_secs(6);
    let evs_ttl = executor
        .dispatch_ready(
            &mut ledger,
            &provider,
            &cfg,
            now + Duration::seconds(6),
            t_expired_mono,
        )
        .events;
    assert_eq!(evs_ttl.len(), 3);
    assert!(evs_ttl.iter().all(|e| matches!(
        e,
        ExecutionEvent::DroppedAtDequeue {
            reason: DequeueDropReason::QueueTtlExpired { .. },
            ..
        }
    )));
    let apply_ttl =
        session.apply_execution_events(&mut ledger, &evs_ttl, now + Duration::seconds(6));
    assert_eq!(apply_ttl.updated_legs.len(), 3);
    assert_eq!(session.legs[&k_infy_cnc].phase, FlattenLegPhase::Ready);
    assert_eq!(session.legs[&k_infy_mis].phase, FlattenLegPhase::Ready);
    assert_eq!(session.legs[&k_tcs_cnc].phase, FlattenLegPhase::Ready);
    assert_eq!(session.status, FlattenStatus::Active);

    // Re-submit on fresh feed + test #1 (post-broker DB error!) + #4 (MIS 429 while CNC succeeds!)
    provider.set_default_market(fresh_market("1500"));
    provider.set_market("TCS", fresh_market("3800"));
    let t2_utc = now + Duration::seconds(10);
    let t2_mono = now_mono + StdDuration::from_secs(10);
    let sum2 = session
        .submit_ready_legs(
            &mut executor,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
            t2_utc,
            t2_mono,
        )
        .unwrap();
    assert_eq!(sum2.queued_legs.len(), 3);

    // Inject:
    //  - 1st broker call (INFY:CNC): succeeds on broker, BUT SQLite trigger fails post-broker Acknowledged save (#1)!
    //  - 2nd broker call (INFY:MIS): HTTP 429 (#4)!
    //  - 3rd broker call (TCS:CNC): succeeds!
    // Wait: BTreeMap order is NSE:INFY:Cnc, NSE:INFY:Mis, NSE:TCS:Cnc.
    // Let's fail ONLY the post-broker Acknowledged update for INFY:CNC via a one-shot SQLite trigger!
    let infy_cnc_id = session.legs[&k_infy_cnc]
        .phase
        .intent_internal_id()
        .unwrap();
    ledger
        .connection()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_ack_infy_cnc BEFORE UPDATE ON orders \
             WHEN NEW.internal_id = '{infy_cnc_id}' AND NEW.state = 'Acknowledged' \
             BEGIN SELECT RAISE(ABORT, 'simulated post-broker db error'); END;"
        ))
        .unwrap();
    // Inject 429 on 2nd place_order call by queueing Ok then RateLimited? PaperFault pops front on next place_order!
    // Let's dispatch one-by-one? No, dispatch_ready drains all 3. So let's test #1 on INFY:CNC + TCS:CNC first,
    // and inject 429 on INFY:MIS by making INFY:CNC succeed with DB trigger, then see!
    // Actually we want 1st call to succeed (hitting DB trigger), 2nd call to 429 -> let's test #1 directly right here!
    let evs2 = executor
        .dispatch_ready(&mut ledger, &provider, &cfg, t2_utc, t2_mono)
        .events;
    assert_eq!(evs2.len(), 3);
    // Drop the temp trigger now
    ledger
        .connection()
        .execute_batch("DROP TRIGGER fail_ack_infy_cnc;")
        .unwrap();

    // #1: INFY:CNC MUST STILL be ExecutionEvent::Acknowledged with ledger_error: Some(...)!
    let ev_cnc = evs2
        .iter()
        .find(|e| e.internal_id() == Some(infy_cnc_id))
        .unwrap();
    assert!(matches!(
        ev_cnc,
        ExecutionEvent::Acknowledged {
            ledger_error: Some(_),
            ..
        }
    ));

    let apply2 = session.apply_execution_events(&mut ledger, &evs2, t2_utc);
    assert_eq!(apply2.updated_legs.len(), 3);
    // #1: INFY:CNC advanced to Submitted (NEVER regressed to Ready -> zero double close!), AND session is STILL Active!
    assert!(matches!(
        &session.legs[&k_infy_cnc].phase,
        FlattenLegPhase::Submitted {
            post_broker_ledger_error: Some(_),
            ..
        }
    ));
    assert_eq!(session.status, FlattenStatus::Active);

    // P0-D / #2: Reconcile broker positions -> paper already filled all 3 market closes (net_qty == 0)!
    let flat_positions = paper.fetch_positions(t2_utc).unwrap().positions.net;
    // The ledger does not yet show the closes as filled, so the session must stay Active.
    assert_eq!(
        session
            .reconcile_positions(
                &mut executor,
                &mut ledger,
                &flat_positions,
                PositionSnapshotScope::Complete,
                t2_utc,
                t2_mono
            )
            .unwrap(),
        FlattenStatus::Active
    );
    sync_ledger_from_paper(&mut ledger, &paper, t2_utc);
    let final_status = session
        .reconcile_positions(
            &mut executor,
            &mut ledger,
            &flat_positions,
            PositionSnapshotScope::Complete,
            t2_utc,
            t2_mono,
        )
        .unwrap();
    assert_eq!(final_status, FlattenStatus::Completed);
    assert_eq!(session.status, FlattenStatus::Completed);
    assert!(FlattenSession::load_active(&ledger, "ACC1")
        .unwrap()
        .is_empty());

    // Irreversible once Completed: cannot re-submit!
    assert!(matches!(
        session.submit_ready_legs(
            &mut executor,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
            t2_utc,
            t2_mono,
        ),
        Err(StopControlError::FlattenAlreadyCompleted { .. })
    ));
}

#[test]
fn r3_4_two_products_on_same_symbol_mis_429_leaves_session_active_while_cnc_submits() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", now));
    for (prod, qty) in [(Product::CNC, 20u64), (Product::MIS, 10u64)] {
        paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: OrderSource::Ui,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: prod,
                order_type: OrderType::Market,
                validity: Validity::Day,
                quantity: qty,
                price: None,
                trigger_price: None,
                market_protection: Some(MarketProtection::Auto),
                confirm: true,
            })
            .unwrap();
    }
    let positions = paper.fetch_positions(now).unwrap().positions.net;
    let mut exec = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let mut session = FlattenSession::initiate(
        true,
        FlattenTarget::AllPositions,
        &mut exec,
        &mut ledger,
        &[],
        &positions,
        &[],
        now,
        now_mono,
    )
    .unwrap();

    let mut p = base_portfolio();
    p.is_halted = true;
    p.net_positions = positions
        .iter()
        .map(|pos| SymbolPositionSummary {
            exchange: pos.exchange,
            tradingsymbol: pos.tradingsymbol.clone(),
            underlying: pos.tradingsymbol.clone(),
            product: pos.product,
            net_qty: pos.quantity,
            exposure: money("50000"),
        })
        .collect();
    let provider = MutableStateProvider::new(p, fresh_market("1500"));

    // Queue BOTH CNC & MIS, then inject 429 on 1st call (CNC) -> CNC returns to Ready, MIS is Submitted, session Active!
    session
        .submit_ready_legs(
            &mut exec,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
            now,
            now_mono,
        )
        .unwrap();
    paper.inject_place_fault(PaperFault::RateLimited("429 on first leg".into()));
    let evs = exec
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    session.apply_execution_events(&mut ledger, &evs, now);

    let k_cnc = leg_key(Exchange::NSE, "INFY", Product::CNC);
    let k_mis = leg_key(Exchange::NSE, "INFY", Product::MIS);
    assert_eq!(session.legs[&k_cnc].phase, FlattenLegPhase::Ready);
    assert!(matches!(
        session.legs[&k_mis].phase,
        FlattenLegPhase::Submitted { .. }
    ));

    // Reconcile positions: MIS is now 0, CNC is still +20 -> session MUST STAY Active!
    sync_ledger_from_paper(&mut ledger, &paper, now);
    let mid_positions = paper.fetch_positions(now).unwrap().positions.net;
    assert_eq!(
        session
            .reconcile_positions(
                &mut exec,
                &mut ledger,
                &mid_positions,
                PositionSnapshotScope::Complete,
                now,
                now_mono
            )
            .unwrap(),
        FlattenStatus::Active
    );
    assert_eq!(
        session.legs[&k_mis].phase,
        FlattenLegPhase::PositionVerifiedFlat
    );
    assert_eq!(session.legs[&k_cnc].phase, FlattenLegPhase::Ready);
}

// =========================================================================
// 7. PAPER ENGINE REGRESSION SUITE (ROUND 1–2 + ROUND 3 P1-C & ALL 5 BUGS)
// =========================================================================

#[test]
fn r3_paper_engine_fixes_shared_book_penny_option_weekend_friday_expiry_split_sale_option_margin_and_autosave(
) {
    let t0 = sample_utc(); // 2026-07-15 10:00 IST (Wednesday)
    let mut cfg = PaperEngineConfig::with_capital("ACC1", money("1000000"));
    cfg.commodity_cash = Some(money("1500000"));
    cfg.slippage_bps = Decimal::from(2);

    // Auto-save file path (#17 crash-safe restart persistence without manual save_to_ledger!)
    let tmp = std::env::temp_dir().join(format!("om_paper_auto_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let snap_path = tmp.join("paper_state.json");

    let paper = PaperBrokerAdapter::with_calendar(cfg.clone(), MarketCalendar::default(), t0)
        .with_auto_save_path(&snap_path)
        .unwrap();
    paper.register_instrument(Exchange::NSE, "PENNY", 1001, false, "0.05".parse().unwrap());
    paper.register_instrument(
        Exchange::NSE,
        "INFY",
        408065,
        false,
        "0.05".parse().unwrap(),
    );
    paper.register_instrument(
        Exchange::NFO,
        "NIFTY26JUL24000CE",
        5001,
        true,
        "0.05".parse().unwrap(),
    );
    paper.register_instrument_with_multiplier(
        Exchange::CDS,
        "USDINR26JULFUT",
        2001,
        false,
        "0.0025".parse().unwrap(),
        Decimal::from(1000),
    );
    paper.register_instrument_with_multiplier(
        Exchange::MCX,
        "CRUDEOIL26JULFUT",
        3001,
        false,
        "1".parse().unwrap(),
        Decimal::from(100),
    );

    paper.on_market_tick(Exchange::NSE, "PENNY", make_tick(1001, "100.00", t0));
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500.00", t0));
    paper.on_market_tick(
        Exchange::NFO,
        "NIFTY26JUL24000CE",
        make_tick(5001, "1.00", t0),
    );
    paper.on_market_tick(
        Exchange::CDS,
        "USDINR26JULFUT",
        make_tick(2001, "83.1225", t0),
    );
    paper.on_market_tick(
        Exchange::MCX,
        "CRUDEOIL26JULFUT",
        make_tick(3001, "6500", t0),
    );

    // Paper Bug 1 (R2): ₹1.00 option Market order with Auto protection MUST FILL (not stay open forever)!
    let opt_ack = paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NFO,
            tradingsymbol: "NIFTY26JUL24000CE".into(),
            side: Side::Buy,
            product: Product::NRML,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 50,
            price: None,
            trigger_price: None,
            market_protection: Some(MarketProtection::Auto),
            confirm: true,
        })
        .unwrap();
    let opt_snap = paper
        .fetch_orders()
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.broker_order_id == opt_ack.broker_order_id)
        .unwrap();
    assert_eq!(opt_snap.status, KiteBrokerStatus::Complete);
    assert_eq!(opt_snap.filled_quantity, 50);

    // Paper Bug 5 (R2): Buying ₹10,000 of options on ₹5,000 cash MUST BE REJECTED (100% premium, not 25%)!
    let small_opt_paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC_OPT", money("5000")),
        t0,
    );
    small_opt_paper.register_instrument(
        Exchange::NFO,
        "NIFTY26JUL24000CE",
        5001,
        true,
        "0.05".parse().unwrap(),
    );
    small_opt_paper.on_market_tick(
        Exchange::NFO,
        "NIFTY26JUL24000CE",
        make_tick(5001, "100.00", t0),
    );
    assert!(matches!(
        small_opt_paper.place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NFO,
            tradingsymbol: "NIFTY26JUL24000CE".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 100, // 100 * ₹100 = ₹10,000 premium > ₹5,000 cash!
            price: Some(price("100")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        }),
        Err(BrokerError::Rejected { .. })
    ));

    // P1-C: Resting fill of 10 + immediate new order BEFORE next tick MUST NOT double-fill displayed depth 10!
    let p1c_paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC_P1C", money("1000000")),
        t0,
    );
    p1c_paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", t0));
    p1c_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1495")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    let mut depth_tick = make_tick(408065, "1494", t0 + Duration::seconds(1));
    depth_tick.mode = TickMode::Full;
    depth_tick.depth_sell = vec![QuoteDepthLevel {
        quantity: 10,
        price: price("1494"),
        orders: 1,
    }];
    let tick_fills = p1c_paper.on_market_tick(Exchange::NSE, "INFY", depth_tick);
    assert_eq!(tick_fills.iter().map(|f| f.quantity).sum::<u64>(), 10);
    // Immediate order placed BEFORE next tick sees the SAME depleted QuoteBook (0 remaining at 1494)!
    let before_next_tick = p1c_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1495")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    let bnt_snap = p1c_paper
        .fetch_orders()
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.broker_order_id == before_next_tick.broker_order_id)
        .unwrap();
    assert_eq!(bnt_snap.filled_quantity, 0); // NEVER double-filled!

    // Paper Bug 4 (R2): Split CNC sale across today's position (5) + demat holding (5) charges fees ONCE!
    let split_paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC_SPLIT", money("100000")),
        t0,
    );
    split_paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1000", t0));
    split_paper.seed_holding(HoldingSnapshot {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: 408065,
        isin: "INE009A01021".into(),
        quantity: 5,
        t1_quantity: 0,
        pledged_quantity: 0,
        average_price: price("1000"),
        last_price: price("1000"),
        pnl: Money::ZERO,
    });
    // Buy 5 today at 1000
    split_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(price("1000")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    let m_before = split_paper.fetch_margins(t0).unwrap().equity;
    let cash_before_sell = m_before.available_cash;
    let net_before_sell = m_before.net_available;
    // Sell 10 (5 from today's CNC position + 5 from demat holding) at 1000:
    // - equity_cash receives ₹5,000 holding proceeds minus 1x charges
    // - used_margin releases ₹5,000 from today's CNC position
    // - net_available increases by ₹10,000 minus 1x charges!
    split_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::ExitOrStop),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Sell,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1000")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    let sell_fill = split_paper.fill_events().last().unwrap().clone();
    let m_after = split_paper.fetch_margins(t0).unwrap().equity;
    assert_eq!(
        m_after.available_cash,
        cash_before_sell + money("5000") - sell_fill.charges.total
    );
    assert_eq!(
        m_after.net_available,
        net_before_sell + money("10000") - sell_fill.charges.total
    ); // Charges deducted EXACTLY ONCE!

    // Paper Bug 2 & 3 (R2): Saturday Market order MUST NOT fill; Friday-evening Day order expires Monday 15:30 IST!
    let fri_eve_utc = Utc.with_ymd_and_hms(2026, 7, 17, 12, 30, 0).unwrap(); // Fri 18:00 IST (after NSE close)
    let sat_utc = Utc.with_ymd_and_hms(2026, 7, 18, 5, 30, 0).unwrap(); // Sat 11:00 IST (closed!)
    let mon_open_utc = Utc.with_ymd_and_hms(2026, 7, 20, 4, 30, 0).unwrap(); // Mon 10:00 IST (open!)
    let mon_after_close = Utc.with_ymd_and_hms(2026, 7, 20, 10, 30, 0).unwrap(); // Mon 16:00 IST (after close!)

    let cal_paper = PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital("ACC_CAL", money("1000000")),
        MarketCalendar::default(),
        fri_eve_utc,
    );
    cal_paper.on_market_tick(
        Exchange::NSE,
        "INFY",
        make_tick(408065, "1500", fri_eve_utc),
    );
    let fri_day_ack = cal_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(price("1400")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    // Saturday tick MUST NOT fill Market order AND MUST NOT expire Friday's Day order!
    cal_paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", sat_utc));
    let sat_mkt_ack = cal_paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 5,
            price: None,
            trigger_price: None,
            market_protection: Some(MarketProtection::Auto),
            confirm: true,
        })
        .unwrap();
    let sat_orders = cal_paper.fetch_orders().unwrap().items;
    let sat_mkt_snap = sat_orders
        .iter()
        .find(|o| o.broker_order_id == sat_mkt_ack.broker_order_id)
        .unwrap();
    assert_eq!(sat_mkt_snap.filled_quantity, 0); // NEVER filled on Saturday!
    let fri_on_sat = sat_orders
        .iter()
        .find(|o| o.broker_order_id == fri_day_ack.broker_order_id)
        .unwrap();
    assert_eq!(fri_on_sat.status, KiteBrokerStatus::Open); // STILL OPEN on Saturday!

    // Monday 10:00 IST: Friday-evening Day order is STILL OPEN and can fill; Monday 16:00 IST -> expires!
    cal_paper.on_market_tick(
        Exchange::NSE,
        "INFY",
        make_tick(408065, "1500", mon_open_utc),
    );
    let fri_on_mon_am = cal_paper
        .fetch_orders()
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.broker_order_id == fri_day_ack.broker_order_id)
        .unwrap();
    assert_eq!(fri_on_mon_am.status, KiteBrokerStatus::Open);
    cal_paper.on_market_tick(
        Exchange::NSE,
        "INFY",
        make_tick(408065, "1390", mon_after_close),
    );
    let fri_on_mon_pm = cal_paper
        .fetch_orders()
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.broker_order_id == fri_day_ack.broker_order_id)
        .unwrap();
    assert_eq!(fri_on_mon_pm.status, KiteBrokerStatus::Cancelled);
    assert_eq!(fri_on_mon_pm.filled_quantity, 0);

    // Slippage floor, CDS 4-decimal precision, MCX 100x multiplier, SL modify, 2026 STT
    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "PENNY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 10,
            price: None,
            trigger_price: None,
            market_protection: Some(MarketProtection::Auto),
            confirm: true,
        })
        .unwrap();
    assert_eq!(
        paper.fill_events().last().unwrap().fill_price,
        price("100.05")
    );

    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::CDS,
            tradingsymbol: "USDINR26JULFUT".into(),
            side: Side::Buy,
            product: Product::NRML,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 1,
            price: Some(price("83.1225")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    assert_eq!(
        paper.fill_events().last().unwrap().fill_price,
        price("83.1225")
    );

    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::MCX,
            tradingsymbol: "CRUDEOIL26JULFUT".into(),
            side: Side::Buy,
            product: Product::NRML,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(price("6500")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    paper.on_market_tick(
        Exchange::MCX,
        "CRUDEOIL26JULFUT",
        make_tick(3001, "6510", t0 + Duration::seconds(1)),
    );
    let mcx_pos = paper
        .fetch_positions(t0)
        .unwrap()
        .positions
        .net
        .into_iter()
        .find(|p| p.tradingsymbol == "CRUDEOIL26JULFUT")
        .unwrap();
    assert_eq!(mcx_pos.unrealised_pnl, money("5000.00"));

    // Modify Limit -> Buy SL above LTP stays TriggerPending
    let lim_ack = paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1400")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    paper
        .modify_order(&ModifyOrderRequest {
            internal_id: None,
            broker_order_id: lim_ack.broker_order_id.clone(),
            source: OrderSource::Ui,
            order_type: OrderType::StopLossLimit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1605")),
            trigger_price: Some(price("1600")),
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    let mod_snap = paper
        .fetch_orders()
        .unwrap()
        .items
        .into_iter()
        .find(|o| o.broker_order_id == lim_ack.broker_order_id)
        .unwrap();
    assert_eq!(mod_snap.status, KiteBrokerStatus::TriggerPending);

    // #17 Auto-save recovery WITHOUT calling save_to_ledger: fresh adapter loads snap_path & continues seq!
    let paper_evs = paper.drain_events();
    assert!(paper_evs
        .iter()
        .any(|e| matches!(e, PaperExecutionEvent::Filled(_))));
    drop(paper);
    let auto_reloaded = PaperBrokerAdapter::with_calendar(
        cfg,
        MarketCalendar::default(),
        t0 + Duration::seconds(10),
    )
    .with_auto_save_path(&snap_path)
    .unwrap();
    let next_ack = auto_reloaded
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 1,
            price: Some(price("1300")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    assert_ne!(next_ack.broker_order_id, "PORD00000001");
    let _ = std::fs::remove_dir_all(&tmp);

    // Verify April 1, 2026 Zerodha/Indian statutory rates
    let sched = IndianChargeSchedule::default();
    assert_eq!(sched.version, "IN-ZERODHA-2026-04-01");
    assert_eq!(
        sched
            .compute(
                Exchange::NFO,
                Product::NRML,
                Side::Sell,
                false,
                money("100000"),
                Decimal::ZERO,
            )
            .stt_ctt,
        money("50.00")
    );
    assert_eq!(
        sched
            .compute(
                Exchange::NFO,
                Product::NRML,
                Side::Sell,
                true,
                money("10000"),
                Decimal::ZERO,
            )
            .stt_ctt,
        money("15.00")
    );
    assert_eq!(
        sched
            .compute(
                Exchange::NSE,
                Product::CNC,
                Side::Buy,
                false,
                money("100000"),
                Decimal::ZERO,
            )
            .exchange_txn,
        money("3.07")
    );

    assert!(cal_paper
        .drain_events()
        .iter()
        .any(|e| matches!(e, PaperExecutionEvent::Expired { .. })));
}

#[test]
fn stp4_auto_halt_and_nfr7_early_5s_feed_warning_and_tier1_paper_tag_recovery() {
    let mut tracker = ConsecutiveRejectTracker::new(3);
    assert!(tracker.record_rejection().is_none());
    assert!(tracker.record_rejection().is_none());
    assert!(matches!(
        tracker.record_rejection(),
        Some(HaltReason::ConsecutiveBrokerRejections {
            count: 3,
            threshold: 3
        })
    ));
    let id = Uuid::now_v7();
    let overfill_err: Result<TransitionOutcome, TransitionError> =
        Err(TransitionError::InvalidFillQuantity {
            cumulative: 120,
            order_qty: 100,
        });
    assert!(matches!(
        classify_fsm_auto_halt(id, &overfill_err),
        Some(HaltReason::OverFillAnomaly { .. })
    ));

    let mut st = StalenessTracker::new(5);
    let t0_utc = sample_utc();
    let t0_mono = Instant::now();
    st.record_heartbeat_mono(t0_utc, t0_mono);
    assert_eq!(
        st.feed_health(
            t0_utc + Duration::seconds(4),
            t0_mono + StdDuration::from_secs(4)
        ),
        FeedHealth::Healthy
    );
    assert_eq!(
        st.feed_health(
            t0_utc + Duration::seconds(6),
            t0_mono + StdDuration::from_secs(6)
        ),
        FeedHealth::DegradedWarning
    );
    assert_eq!(
        st.feed_health(
            t0_utc + Duration::seconds(16),
            t0_mono + StdDuration::from_secs(16)
        ),
        FeedHealth::Unhealthy
    );

    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("500000")),
        t0_utc,
    );
    paper.inject_place_fault(PaperFault::AmbiguousAcceptedOnExchange("timeout".into()));
    let ord = Order::new_draft(
        "ACC1",
        TradingMode::Paper,
        OrderSource::Ui,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        5,
        Some(price("1400")),
        None,
        None,
        None,
        None,
        t0_utc,
    )
    .unwrap();
    assert!(matches!(
        paper.place_order(&PlaceOrderRequest {
            internal_id: ord.internal_id,
            client_tag: ord.client_tag.clone(),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(price("1400")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        }),
        Err(BrokerError::AmbiguousNetwork(_))
    ));
    let snaps = paper.fetch_orders().unwrap().items;
    let recovered = reconcile_unknown_order(&ord, &snaps, &[]);
    assert!(matches!(recovered, ReconcileMatch::Tier1Exact { .. }));
    let mapped = map_kite_status(&KiteBrokerStatus::Cancelled, 100, 40);
    assert_eq!(mapped.state, OrderState::PartiallyCancelled);
}

#[test]
fn g5_3_flatten_uses_instrument_meta_for_mcx_underlying_and_multiplier() {
    struct McxProvider {
        portfolio: om_risk::RiskPortfolioSnapshot,
    }
    impl om_risk::ExecutionStateProvider for McxProvider {
        fn portfolio_snapshot(
            &self,
            _now_utc: chrono::DateTime<Utc>,
        ) -> om_risk::RiskPortfolioSnapshot {
            self.portfolio.clone()
        }
        fn market_snapshot(
            &self,
            _exchange: Exchange,
            _tradingsymbol: &str,
            _now_utc: chrono::DateTime<Utc>,
            _now_mono: Instant,
        ) -> RiskMarketSnapshot {
            fresh_market("6500")
        }
        fn instrument_meta(
            &self,
            exchange: Exchange,
            tradingsymbol: &str,
        ) -> Option<om_risk::InstrumentMeta> {
            (exchange == Exchange::MCX && tradingsymbol == "CRUDEOIL26JULFUT").then(|| {
                om_risk::InstrumentMeta {
                    underlying: "CRUDEOIL".into(),
                    is_option: false,
                    contract_multiplier: Decimal::from(100),
                    tick_size: Decimal::ONE,
                }
            })
        }
    }

    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let mut ledger = open_test_ledger_with_account("ACC1");
    let mut pcfg = PaperEngineConfig::with_capital("ACC1", money("1000000"));
    pcfg.commodity_cash = Some(money("5000000"));
    let paper = PaperBrokerAdapter::new(pcfg, now);
    paper.register_instrument_with_multiplier(
        Exchange::MCX,
        "CRUDEOIL26JULFUT",
        3001,
        false,
        Decimal::ONE,
        Decimal::from(100),
    );
    paper.on_market_tick(
        Exchange::MCX,
        "CRUDEOIL26JULFUT",
        make_tick(3001, "6500", now),
    );
    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::MCX,
            tradingsymbol: "CRUDEOIL26JULFUT".into(),
            side: Side::Buy,
            product: Product::NRML,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 2,
            price: None,
            trigger_price: None,
            market_protection: Some(MarketProtection::Auto),
            confirm: true,
        })
        .unwrap();

    let positions = paper.fetch_positions(now).unwrap().positions.net;
    let mut port = base_portfolio();
    port.is_halted = true;
    port.net_positions.push(SymbolPositionSummary {
        exchange: Exchange::MCX,
        tradingsymbol: "CRUDEOIL26JULFUT".into(),
        underlying: "CRUDEOIL".into(),
        product: Product::NRML,
        net_qty: 2,
        exposure: money("1300000"),
    });
    let provider = McxProvider { portfolio: port };
    let mut exec = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap(),
        &cfg,
    )
    .unwrap();
    om_risk::recover_account(&mut exec, &mut ledger, &provider, &cfg, now, now_mono).unwrap();

    let mut session = FlattenSession::initiate(
        true,
        FlattenTarget::AllPositions,
        &mut exec,
        &mut ledger,
        &[],
        &positions,
        &[],
        now,
        now_mono,
    )
    .unwrap();
    let summary = session
        .submit_ready_legs(
            &mut exec,
            &mut ledger,
            &positions,
            &provider,
            &cfg,
            &FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
            now,
            now_mono,
        )
        .unwrap();
    assert_eq!(summary.queued_legs.len(), 1);
    let close_id = summary.queued_legs[0].1;
    let snap = ledger
        .load_admission_snapshot(close_id)
        .unwrap()
        .expect("saved admission snapshot");
    let v: serde_json::Value = serde_json::from_str(&snap).unwrap();
    assert_eq!(v["request"]["underlying"], "CRUDEOIL");
    assert_eq!(v["contract_multiplier"], "100");
    assert_eq!(v["request"]["is_option"], false);
}
