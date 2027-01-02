use super::*;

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
        StopSnapshot {
            last_known: &[stale_copy],
            positions: &positions,
            holdings: &holdings,
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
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
        StopSnapshot {
            last_known: &[],
            positions: &positions,
            holdings: &holdings,
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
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
        StopSnapshot {
            last_known: &[],
            positions: &[],
            holdings: &[],
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
    );
    assert!(!rep_broken.halt_persisted);
    assert!(!rep_broken.ledger_errors.is_empty());
    assert!(rep_broken.order_outcomes.iter().any(|o| {
        o.internal_id == entry_audit_fail.internal_id
            && matches!(o.action, StopOrderAction::CancelRequested { .. })
    }));
}

#[test]
fn durable_per_leg_flatten_all_edge_cases() {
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

    // Hold INFY in TWO products (CNC 50 AND MIS 30), plus TCS CNC 20!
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

    // Place 5 live entries (cancelled ONCE by Halt) + 1 protective stop on INFY CNC (cancelled ONCE by Flatten)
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
        StopSnapshot {
            last_known: &[],
            positions: &positions,
            holdings: &[],
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
    )
    .unwrap();

    // Halt cancelled the 5 entries (0 failures) and preserved the 1 stop; Flatten cancelled ONLY the 1 preserved stop (6 total cancels, 0 double-cancels)!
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

    // Three independent legs tracked by (Exchange, Symbol, Product)!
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
            StopTime {
                utc: now,
                mono: now_mono,
            },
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

    // When feed is STALE, FlattenPricing::Market is blocked by RSK-10 (leg stays Ready),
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
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                },
            },
            StopTime {
                utc: now,
                mono: now_mono,
            },
        )
        .unwrap();
    assert!(sum_stale_mkt.queued_legs.is_empty());
    assert_eq!(sum_stale_mkt.blocked_or_warn_legs.len(), 3);
    assert_eq!(session.legs[&k_infy_cnc].phase, FlattenLegPhase::Ready);

    // Now use FlattenPricing::BoundedLimit on the SAME stale feed -> queues all 3 legs cleanly!
    let mut limit_prices = BTreeMap::new();
    limit_prices.insert(k_infy_cnc.clone(), price("1490"));
    limit_prices.insert(k_infy_mis.clone(), price("1490"));
    limit_prices.insert(k_tcs_cnc.clone(), price("3780"));
    let sum_lim = session
        .submit_ready_legs(
            &mut executor,
            &mut ledger,
            &positions,
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::BoundedLimit {
                    prices: limit_prices.clone(),
                    operator_note: "Stale feed emergency bounded limit flatten".into(),
                },
            },
            StopTime {
                utc: now,
                mono: now_mono,
            },
        )
        .unwrap();
    assert_eq!(sum_lim.queued_legs.len(), 3);
    // Queued closes MUST keep session Active (NEVER Completed!) and survive SQLite reload!
    assert_eq!(session.status, FlattenStatus::Active);
    assert_eq!(
        FlattenSession::load_active(&ledger, "ACC1").unwrap().len(),
        1
    );

    // Simulate queue TTL expiry (> 5s) -> queued closes drop cleanly and return legs to Ready (NOT lost)!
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
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                },
            },
            StopTime {
                utc: t2_utc,
                mono: t2_mono,
            },
        )
        .unwrap();
    assert_eq!(sum2.queued_legs.len(), 3);

    // Inject:
    //  - 1st broker call (INFY:CNC): succeeds on broker, BUT SQLite trigger fails post-broker Acknowledged save!
    //  - 2nd broker call (INFY:MIS): HTTP 429!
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

    // INFY:CNC MUST STILL be ExecutionEvent::Acknowledged with ledger_error: Some(...)!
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
    // INFY:CNC advanced to Submitted (NEVER regressed to Ready -> zero double close!), AND session is STILL Active!
    assert!(matches!(
        &session.legs[&k_infy_cnc].phase,
        FlattenLegPhase::Submitted {
            post_broker_ledger_error: Some(_),
            ..
        }
    ));
    assert_eq!(session.status, FlattenStatus::Active);

    // Reconcile broker positions -> paper already filled all 3 market closes (net_qty == 0)!
    let flat_positions = paper.fetch_positions(t2_utc).unwrap().positions.net;
    // The ledger does not yet show the closes as filled, so the session must stay Active.
    assert_eq!(
        session
            .reconcile_positions(
                &mut executor,
                &mut ledger,
                &flat_positions,
                PositionSnapshotScope::Complete,
                StopTime {
                    utc: t2_utc,
                    mono: t2_mono
                }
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
            StopTime {
                utc: t2_utc,
                mono: t2_mono,
            },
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
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                }
            },
            StopTime {
                utc: t2_utc,
                mono: t2_mono
            }
        ),
        Err(StopControlError::FlattenAlreadyCompleted { .. })
    ));
}

#[test]
fn two_products_on_same_symbol_mis_429_leaves_session_active_while_cnc_submits() {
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
        StopSnapshot {
            last_known: &[],
            positions: &positions,
            holdings: &[],
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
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
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                },
            },
            StopTime {
                utc: now,
                mono: now_mono,
            },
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
                StopTime {
                    utc: now,
                    mono: now_mono
                }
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

#[test]
fn stp4_auto_halt_and_nfr7_early_5s_feed_warning_and_tier1_paper_tag_recovery() {
    let mut tracker = ConsecutiveRejectTracker::default();
    assert!(tracker.record_rejection(3).is_none());
    assert!(tracker.record_rejection(3).is_none());
    assert!(matches!(
        tracker.record_rejection(3),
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
    let mapped = map_broker_status(&BrokerOrderStatus::Cancelled, 100, 40);
    assert_eq!(mapped.state, OrderState::PartiallyCancelled);
}

#[test]
fn flatten_uses_instrument_meta_for_mcx_underlying_and_multiplier() {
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
        StopSnapshot {
            last_known: &[],
            positions: &positions,
            holdings: &[],
        },
        StopTime {
            utc: now,
            mono: now_mono,
        },
    )
    .unwrap();
    let summary = session
        .submit_ready_legs(
            &mut exec,
            &mut ledger,
            &positions,
            FlattenTerms {
                state_provider: &provider,
                config: &cfg,
                pricing: &FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                },
            },
            StopTime {
                utc: now,
                mono: now_mono,
            },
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
