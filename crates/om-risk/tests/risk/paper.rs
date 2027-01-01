use super::*;

#[test]
fn paper_engine_fixes_shared_book_penny_option_weekend_friday_expiry_split_sale_option_margin_and_autosave(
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
    assert_eq!(opt_snap.status, BrokerOrderStatus::Complete);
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
        PaperEngineConfig::with_capital("ACC_PAPER", money("1000000")),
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
    assert_eq!(fri_on_sat.status, BrokerOrderStatus::Open); // STILL OPEN on Saturday!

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
    assert_eq!(fri_on_mon_am.status, BrokerOrderStatus::Open);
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
    assert_eq!(fri_on_mon_pm.status, BrokerOrderStatus::Cancelled);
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
    assert_eq!(mod_snap.status, BrokerOrderStatus::TriggerPending);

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
fn disk_backed_export_fails_closed_when_journal_missing_or_truncated_without_in_memory_fallback() {
    let t0 = sample_utc();
    let tmp = std::env::temp_dir().join(format!("om-paper-export-guard-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    let snap_path = tmp.join("paper.json");
    let journal_path = tmp.join("paper.json.journal.ndjson");

    let cfg = PaperEngineConfig::with_capital("PAPER-EXP", money("500000"));
    let paper = PaperBrokerAdapter::with_calendar(cfg, MarketCalendar::default(), t0)
        .with_auto_save_path(&snap_path)
        .unwrap();
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500.00", t0));

    // Place a limit order -> appends journal seq >= 1.
    let ack = paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Cli,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(price("1500.00")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
    assert!(journal_path.exists());

    // Healthy disk-backed export succeeds off-lock and includes the committed order.
    let ok_json = paper.export_saved_json(t0).unwrap();
    assert!(ok_json.contains(&ack.broker_order_id));

    // Missing journal while committed seq > 0 MUST fail closed (never silently export base and
    // never fall back to full-history in-memory clone under the broker mutex).
    let saved_journal = std::fs::read(&journal_path).unwrap();
    std::fs::remove_file(&journal_path).unwrap();
    let err_missing = paper.export_saved_json(t0).unwrap_err();
    assert!(
        err_missing.to_string().contains("missing")
            || err_missing.to_string().contains("did not settle"),
        "expected missing journal error, got: {err_missing}"
    );

    // Truncated/empty journal before committed seq MUST also fail closed.
    std::fs::write(&journal_path, b"").unwrap();
    let err_trunc = paper.export_saved_json(t0).unwrap_err();
    assert!(
        err_trunc.to_string().contains("ended at seq 0")
            || err_trunc.to_string().contains("did not settle"),
        "expected truncated journal error, got: {err_trunc}"
    );

    // Restoring the journal makes export succeed again cleanly.
    std::fs::write(&journal_path, &saved_journal).unwrap();
    let ok_again = paper.export_saved_json(t0).unwrap();
    assert!(ok_again.contains(&ack.broker_order_id));
    let _ = std::fs::remove_dir_all(&tmp);
}
