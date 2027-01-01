use super::*;

#[test]
fn rsk1_to_rsk11_including_stale_margins_mcx_multiplier_untrapped_exits_and_double_sell_block() {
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

    // 24-hour-old margin snapshot MUST fail closed for new risk!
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
