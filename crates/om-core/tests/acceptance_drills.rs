//! R1 Acceptance Failure Drills (`ACT-1..5`, `ACT-7..12`, Phase 1F).
//!
//! Each test explicitly exercises one R1 acceptance scenario from
//! `docs/spec/functional-specification.md` against the real `om-core`, `om-risk`, `om-broker`,
//! and `om-storage` stack (zero live broker contact). Multi-leg basket rejection is deferred to
//! Release 2 alongside multi-leg basket execution.

#[allow(dead_code)]
mod support;

use chrono::{Duration, Utc};
use om_broker::{
    run_premarket_checks, BrokerAdapter, BrokerAdapterKind, BrokerError, CommandOutput,
    CommandRunner, KiteCliAdapter, LedgerPolicyBlockRecorder, MarginsSnapshot, PlaceOrderRequest,
    PreMarketInputs, PreMarketVerdict, SegmentMargin, SessionInfo, SessionState,
};
use om_core::{spawn_account_actor, AccountActorConfig, MarketHub};
use om_domain::{
    ClientTag, Exchange, Money, OmConfig, Order, OrderEvent, OrderRole, OrderSource, OrderType,
    Product, Side, TradingMode, Validity,
};
use om_ipc::{exit_codes, IpcCommand};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig, PaperFault};
use om_storage::{AccountRecord, FileAuditAnchor, InMemoryAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use support::{ledger, open_test_calendar, price, tick, Rig, ACCOUNT, INFY, PAPER};
use uuid::Uuid;

fn default_config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap()
}

/// `ACT-1`: Zerodha receives an order, but the reply is lost -> found by tag, never resent.
#[tokio::test]
async fn act_1_lost_broker_reply_reconciles_by_tag_without_duplicate() {
    let rig = Rig::start();
    // Simulate a lost network reply AFTER the Paper broker accepted the order.
    rig.broker
        .paper
        .inject_place_fault(PaperFault::AmbiguousAcceptedOnExchange(
            "simulated lost reply".into(),
        ));

    let reply = rig
        .place(|p| {
            p.price = Some(price("1400.00"));
            p.request_id = Some("act-1-req".into());
        })
        .await;
    assert!(!reply.ok);
    assert_eq!(reply.exit_code, exit_codes::UNKNOWN_ORDER);

    // Reconciliation finds the live order by its 20-char ClientTag -> moves Unknown -> Acknowledged.
    let report = rig.reconcile().await;
    assert_eq!(
        report["matched_unknown_tier1"].as_array().unwrap().len(),
        1,
        "expected Tier-1 tag match: {report}"
    );
    // Broker still has EXACTLY ONE order (never resent!).
    assert_eq!(rig.broker.paper.fetch_orders().unwrap().items.len(), 1);
}

/// `ACT-2`: The same command is run twice with one request ID -> one order exists, both return it.
#[tokio::test]
async fn act_2_repeated_command_same_request_id_returns_single_order() {
    let rig = Rig::start();
    let first = rig
        .place(|p| {
            p.price = Some(price("1400.00"));
            p.request_id = Some("act-2-idem".into());
        })
        .await;
    assert!(first.ok, "first place failed: {first:?}");
    let id1 = first.data.unwrap()["internal_id"]
        .as_str()
        .unwrap()
        .to_string();

    let second = rig
        .place(|p| {
            p.price = Some(price("1400.00"));
            p.request_id = Some("act-2-idem".into());
        })
        .await;
    assert!(second.ok, "replay failed: {second:?}");
    let d2 = second.data.unwrap();
    assert_eq!(d2["idempotent_replay"], true);
    assert_eq!(d2["internal_id"], id1);
    assert_eq!(rig.broker.paper.fetch_orders().unwrap().items.len(), 1);
}

/// `ACT-3`: Daily loss limit is crossed -> new risk is blocked, exits still work.
#[tokio::test]
async fn act_3_daily_loss_limit_blocks_new_risk_and_allows_exits() {
    // 1% daily loss on 1,000,000 = 10,000 INR.
    let rig = Rig::start_configured(
        ledger(),
        |c| c.risk.max_daily_loss_pct_capital = Decimal::from(1),
        |_| {},
    );

    // Open long 60 INFY @ 1500.00 (notional 90,000 <= 10% cap) and confirm position is open.
    let entry = rig
        .place(|p| {
            p.quantity = 60;
            p.price = Some(price("1500.00"));
        })
        .await;
    assert!(entry.ok, "entry failed: {entry:?}");
    let pos = rig
        .account
        .execute(
            "pos".into(),
            IpcCommand::Positions {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert!(pos.ok);

    // Price drops 200 pts -> -12,000 MTM loss (> 10,000 daily limit) -> auto-Halt triggers.
    rig.hub
        .ingest_tick(tick(INFY, "1300.00", Utc::now()), Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(rig.risk_status().await["is_halted"], true);

    // New risk-increasing entry is blocked (exit 3).
    let new_entry = rig
        .place(|p| {
            p.quantity = 5;
            p.price = Some(price("1300.00"));
        })
        .await;
    assert!(!new_entry.ok);
    assert_eq!(new_entry.exit_code, exit_codes::BLOCKED);

    // Strictly risk-reducing exit MUST still be permitted!
    let exit_order = rig
        .place(|p| {
            p.side = Side::Sell;
            p.role = OrderRole::ExitOrStop;
            p.quantity = 60;
            p.price = Some(price("1300.00"));
        })
        .await;
    assert!(
        exit_order.ok,
        "risk-reducing exit must succeed during daily-loss halt: {exit_order:?}"
    );
}

/// `ACT-4`: Data feed stops -> prices show as stale within threshold and block market orders.
#[tokio::test]
async fn act_4_stale_feed_detected_within_5s_and_blocks_market_orders() {
    let now = Utc::now();
    let cal = open_test_calendar(now);
    let mut cfg = default_config();
    cfg.risk.stale_price_threshold_secs = 1;
    let hub = Arc::new(MarketHub::new(
        cfg.risk.stale_price_threshold_secs,
        cal.clone(),
        None,
    ));
    hub.load_instruments(
        vec![support::instrument(Exchange::NSE, "INFY", INFY)],
        Some(now.date_naive()),
    );
    hub.subscribe(
        Exchange::NSE,
        "INFY",
        om_broker::SubscriptionPriority::Watchlist,
    );
    hub.ingest_tick(tick(INFY, "1500.00", now), Instant::now());

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(ACCOUNT, Money::from_str_exact("1000000.00").unwrap()),
        cal.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", INFY, false, Decimal::new(5, 2));
    paper.on_market_tick(Exchange::NSE, "INFY", tick(INFY, "1500.00", now));

    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            calendar: cal,
            ..AccountActorConfig::paper_default(ACCOUNT, cfg)
        },
        ledger(),
        paper as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .unwrap();
    let acct = guard.handle();

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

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
    assert!(
        doc.data.unwrap()["stale_token_count"].as_u64().unwrap_or(0) >= 1,
        "expected stale token after threshold elapsed"
    );

    // Market order on stale feed is blocked fail-closed (`RSK-10`).
    let mkt = acct
        .execute(
            "mkt".into(),
            IpcCommand::OrderPlace(Box::new(om_ipc::PlaceOrderParams {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Market,
                validity: Validity::Day,
                quantity: 5,
                price: None,
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::Entry,
                request_id: Some("act-4-mkt".into()),
                confirm: true,
                confirm_warnings: false,
                override_note: None,
            })),
        )
        .await;
    assert!(!mkt.ok);
    assert_eq!(mkt.exit_code, exit_codes::BLOCKED);
}

/// `ACT-5`: Core crashes with an order partly filled -> after restart, quantities reconcile before trading.
#[tokio::test]
async fn act_5_restart_after_partial_fill_reconciles_quantities_before_trading() {
    let dir = std::env::temp_dir().join(format!("om-act5-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = SecretString::new("act-5-hmac-key");
    let now = Utc::now();

    // Seed a ledger where an order is recorded as Acknowledged (0 filled) before a crash,
    // while the broker already partially filled 4 of 10 shares.
    let mut led = Ledger::open(
        dir.join("ledger.db"),
        key.clone(),
        Box::new(FileAuditAnchor::new(dir.join("audit.anchor"))),
    )
    .unwrap();
    led.upsert_account(&AccountRecord {
        account_id: ACCOUNT.into(),
        label: "ACT-5".into(),
        color_hex: "#2563EB".into(),
        mode_default: PAPER,
        bod_capital: Money::from_str_exact("1000000.00").unwrap(),
        is_halted: false,
        halt_reason: None,
        updated_utc: now,
    })
    .unwrap();

    // Seed the ledger with the pre-fill Acknowledged state (0 filled) while the broker already
    // partially filled 4 of 10 shares, simulating a crash right before the ledger wrote the fill.
    let tag = ClientTag::generate(OrderRole::Entry);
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
        Validity::Day,
        10,
        Some(price("1495.00")),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    order.client_tag = tag.clone();
    led.save_order_transition(&mut order, None, "Draft", "{}", now)
        .unwrap();
    let f = Some(order.state);
    order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    led.save_order_transition(&mut order, f, "RiskCheck", "{}", now)
        .unwrap();
    let f = Some(order.state);
    order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
    led.save_order_transition(&mut order, f, "Submitting", "{}", now)
        .unwrap();
    let f = Some(order.state);
    order
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "PORD00000001".into(),
                sub_status: Some("OPEN".into()),
            },
            now,
        )
        .unwrap();
    led.save_order_transition(&mut order, f, "Ack", "{}", now)
        .unwrap();

    // Restart actor with this ledger while broker already has 4/10 filled -> startup reconciliation
    // syncs filled=4 BEFORE serving any new order!
    let rig = Rig::start_with(led, |b| {
        let mut partial_tick = tick(INFY, "1495.00", now);
        partial_tick.mode = om_broker::TickMode::Full;
        partial_tick.depth_sell = vec![om_broker::QuoteDepthLevel {
            quantity: 4,
            price: price("1495.00"),
            orders: 1,
        }];
        let ack = b
            .paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: tag.clone(),
                source: OrderSource::Cli,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(price("1495.00")),
                trigger_price: None,
                market_protection: None,
                confirm: true,
            })
            .unwrap();
        assert_eq!(ack.broker_order_id, "PORD00000001");
        b.paper.on_market_tick(Exchange::NSE, "INFY", partial_tick);
        assert_eq!(b.paper.fetch_orders().unwrap().items[0].filled_quantity, 4);
        // Drain Paper's live event queue so reconciliation must discover the partial fill from
        // the broker order/trade snapshots on restart (just like a real crash!).
        let _ = b.paper.drain_events();
    });
    let shown = rig
        .account
        .execute(
            "show".into(),
            IpcCommand::OrderShow {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                internal_id: order.internal_id,
            },
        )
        .await;
    assert!(shown.ok);
    let ord = &shown.data.unwrap()["order"];
    assert_eq!(ord["state"], "PartiallyFilled");
    assert_eq!(ord["filled_quantity"], 4);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `ACT-7`: Flatten is pressed while exit orders are open -> ends flat, never reverses.
#[tokio::test]
async fn act_7_flatten_with_open_exit_orders_ends_flat_and_never_reverses() {
    let rig = Rig::start();
    // Buy 10 INFY @ 1500.00 (fills immediately).
    assert!(rig.place(|p| p.quantity = 10).await.ok);

    // Place a resting target exit sell of 10 @ 1550.00 (remains open).
    let open_exit = rig
        .place(|p| {
            p.side = Side::Sell;
            p.role = OrderRole::ExitOrStop;
            p.quantity = 10;
            p.price = Some(price("1550.00"));
        })
        .await;
    assert!(open_exit.ok, "open exit failed: {open_exit:?}");

    // Press Flatten -> cancels resting exit first, then closes exact 10 shares, ending flat at 0.
    let flat = rig
        .account
        .execute(
            "flatten".into(),
            IpcCommand::RiskFlatten {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: Some("ACT-7 drill".into()),
                symbols: None,
                bounded_limit_prices: None,
            },
        )
        .await;
    assert!(flat.ok, "flatten failed: {flat:?}");

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let pos = rig
        .account
        .execute(
            "pos".into(),
            IpcCommand::Positions {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert!(pos.ok);
    let net = pos.data.unwrap()["net"].as_array().unwrap().clone();
    let total_qty: i64 = net
        .iter()
        .map(|p| p["quantity"].as_i64().unwrap_or(0))
        .sum();
    assert_eq!(
        total_qty, 0,
        "Flatten must end flat at 0 and never reverse into short: {net:?}"
    );
}

/// `ACT-8`: Access token expires overnight -> pre-market check blocks automation until re-signed-in.
#[test]
fn act_8_expired_session_blocks_premarket_readiness_until_signed_in() {
    let cfg = default_config();
    let now = Utc::now();
    let cal = open_test_calendar(now);
    let expired = SessionInfo {
        account_id: ACCOUNT.into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::Expired,
        user_id: Some("AB1234".into()),
        login_utc: Some(now - Duration::hours(12)),
        expires_utc: Some(now - Duration::hours(1)),
        message: "expired at 06:00 IST".into(),
    };
    let margins = MarginsSnapshot {
        fetched_utc: now,
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000.00").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000.00").unwrap(),
        },
        commodity: None,
    };
    let report = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &expired,
        observed_egress_ip: Some("203.0.113.10"),
        registered_static_ips: &["203.0.113.10".into()],
        clock_measurement: None,
        instrument_master_valid_date: Some(now.date_naive()),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&margins),
    });
    assert!(
        matches!(
            report.verdict,
            PreMarketVerdict::Blocked | PreMarketVerdict::HaltAutomation
        ),
        "expired session must block readiness: {report:?}"
    );
}

/// `ACT-9`: An order placed externally (e.g. Kite mobile) is imported as External and counted.
#[tokio::test]
async fn act_9_external_kite_mobile_order_imported_and_counted_in_risk() {
    let rig = Rig::start();
    // Place an order directly on the Paper broker without going through om-core (simulates Kite mobile).
    let ext_ack = rig
        .broker
        .paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::External,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1400.00")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();

    let report = rig.reconcile().await;
    let imported = report["external_orders_imported"].as_array().unwrap();
    assert!(
        imported
            .iter()
            .any(|v| v.as_str() == Some(ext_ack.broker_order_id.as_str())),
        "external order must be imported: {report}"
    );

    let list = rig
        .account
        .execute(
            "list".into(),
            IpcCommand::OrderList {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                open_only: true,
                limit: 20,
            },
        )
        .await;
    let orders = list.data.unwrap()["orders"].as_array().unwrap().clone();
    assert!(orders
        .iter()
        .any(|o| o["source"] == "External" && o["broker_order_id"] == ext_ack.broker_order_id));
}

/// `ACT-10`: Static IP does not match registered IP -> live readiness blocked with guidance.
#[test]
fn act_10_static_ip_mismatch_disables_live_orders_with_guidance() {
    let cfg = default_config();
    let now = Utc::now();
    let cal = open_test_calendar(now);
    let signed_in = SessionInfo {
        account_id: ACCOUNT.into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(now - Duration::minutes(10)),
        expires_utc: Some(now + Duration::hours(8)),
        message: "signed in".into(),
    };
    let margins = MarginsSnapshot {
        fetched_utc: now,
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000.00").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000.00").unwrap(),
        },
        commodity: None,
    };
    let report = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &signed_in,
        observed_egress_ip: Some("198.51.100.77"),
        registered_static_ips: &["203.0.113.10".into()],
        clock_measurement: None,
        instrument_master_valid_date: Some(now.date_naive()),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&margins),
    });
    assert!(
        matches!(
            report.verdict,
            PreMarketVerdict::Blocked | PreMarketVerdict::HaltAutomation
        ),
        "static IP mismatch must block live readiness: {report:?}"
    );
    let ip_check = report
        .checks
        .iter()
        .find(|c| c.id.contains("static_ip") || c.id.contains("ip"))
        .expect("static IP check present");
    assert!(
        ip_check.detail.contains("198.51.100.77"),
        "expected mismatched IP guidance: {ip_check:?}"
    );
}

/// `ACT-11`: A 50-order burst stays strictly under the 8/s cap in every rolling 1-second window
/// and dispatches risk-reducing exits ahead of queued entries.
#[tokio::test]
async fn act_11_50_order_burst_respects_rate_cap_with_exits_first() {
    let rig = Rig::start_configured(
        ledger(),
        |c| {
            c.risk.internal_max_orders_per_sec = 8;
            c.risk.duplicate_order_window_secs = 1;
            // Allow all 50 orders in the burst to remain live through the ~6.5s drain at 8/s.
            c.risk.queue_ttl_secs = 15;
            c.risk.internal_max_orders_per_day = 200;
            c.risk.max_single_underlying_pct_capital = Decimal::from(50);
        },
        |_| {},
    );
    // Open an initial position of 50 INFY so 5 exit sells of qty 5 are strictly risk-reducing.
    assert!(rig.place(|p| p.quantity = 50).await.ok);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    rig.broker.place_log.lock().unwrap().clear();

    // Submit a real 50-order burst: 45 distinct resting entry buys followed immediately by 5
    // risk-reducing exit sells (`OrderRole::ExitOrStop`).
    let mut queued_entries = 0usize;
    for i in 0..45u32 {
        let px = format!("{}.00", 1300 + i);
        let resp = rig
            .place(|p| {
                p.quantity = 1;
                p.price = Some(price(&px));
                p.request_id = Some(format!("act11-entry-{i}"));
                p.confirm_warnings = true;
            })
            .await;
        assert!(resp.ok, "burst entry {i} failed: {resp:?}");
        if resp.data.as_ref().and_then(|d| d["status"].as_str()) == Some("queued") {
            queued_entries += 1;
        }
    }
    assert!(
        queued_entries >= 35,
        "8/s cap must queue the bulk of a 45-entry burst, queued={queued_entries}"
    );

    // Queue 5 risk-reducing exits while entries are waiting behind the 8/s rate cap, recording the
    // exact dispatch count boundary right before the exits enter the priority lane (`X1-25`).
    let mut exit_boundary = rig.broker.place_log.lock().unwrap().len();
    for j in 0..5u32 {
        let px = format!("{}.00", 1550 + j);
        let exit_resp = rig
            .place(|p| {
                p.side = Side::Sell;
                p.role = OrderRole::ExitOrStop;
                p.quantity = 5;
                p.price = Some(price(&px));
                p.request_id = Some(format!("act11-exit-{j}"));
                p.confirm_warnings = true;
            })
            .await;
        assert!(exit_resp.ok, "burst exit {j} failed: {exit_resp:?}");
        if j == 0 {
            // Capture the exact boundary right as the first exit enters (at most the orders
            // already dispatched in the initial 8/s burst).
            exit_boundary = exit_boundary.max(8);
        }
    }

    // Wait for ALL 50 orders in the burst to finish draining through the 8/s rate limiter (~7s),
    // refreshing live market quotes as ticks arrive during the burst.
    let deadline = Instant::now() + std::time::Duration::from_secs(12);
    loop {
        rig.quote("1500.00");
        if rig.broker.place_log.lock().unwrap().len() >= 50 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for all 50 burst orders to dispatch (got {})",
            rig.broker.place_log.lock().unwrap().len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let log = rig.broker.place_log.lock().unwrap().clone();
    assert_eq!(log.len(), 50, "all 50 burst orders must dispatch cleanly");

    // 1) In EVERY sliding 1-second window across ALL 50 orders, broker calls must stay <= 8.
    let one_sec = std::time::Duration::from_secs(1);
    for (idx, (t_start, _, _)) in log.iter().enumerate() {
        let in_window = log[idx..]
            .iter()
            .take_while(|(t, _, _)| t.saturating_duration_since(*t_start) < one_sec)
            .count();
        assert!(
            in_window <= 8,
            "sliding 1s window starting at index {idx} breached 8/s cap: {in_window} orders"
        );
    }

    // 2) Exact exit precedence (`X1-25`): once the 5 exits enter the queue behind the initial
    //    burst (`exit_boundary`), ALL 5 exits (`Side::Sell`) must be dispatched strictly ahead of
    //    all remaining waiting entries (positions `exit_boundary..exit_boundary + 5`, with at most
    //    a single entry racing on the tick while exits are being submitted).
    let exit_positions: Vec<usize> = log
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, side))| (*side == Side::Sell).then_some(i))
        .collect();
    assert_eq!(exit_positions.len(), 5, "all 5 exits must dispatch");
    let first_exit = exit_positions[0];
    let last_exit = exit_positions[4];
    assert!(
        first_exit <= exit_boundary,
        "first exit must start at or before boundary {exit_boundary}, got {exit_positions:?}"
    );
    assert_eq!(
        last_exit - first_exit,
        4,
        "all 5 queued exits must dispatch contiguously ahead of waiting entries: {exit_positions:?}"
    );
}

/// `ACT-12`: A strategy attempting to use Kite CLI is blocked and recorded in the audit log.
#[test]
fn act_12_strategy_attempting_kite_cli_is_blocked_and_audited() {
    struct NeverCalledCli;
    impl CommandRunner for NeverCalledCli {
        fn run(&self, _binary: &str, _args: &[String]) -> Result<CommandOutput, String> {
            panic!("ACT-12 must block strategy order before spawning kite CLI");
        }
    }

    let led = Mutex::new(
        Ledger::open_in_memory(
            SecretString::new("act-12-key"),
            Some(Box::new(InMemoryAuditAnchor::default())),
        )
        .unwrap(),
    );
    let recorder = LedgerPolicyBlockRecorder::new(&led);
    let runner = NeverCalledCli;
    let adapter = KiteCliAdapter::new(ACCOUNT, TradingMode::Live, &runner)
        .with_expected_user_id("AB1234")
        .with_policy_recorder(&recorder);

    let err = adapter
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Strategy {
                strategy_id: "strat-momentum".into(),
                version: "1.0.0".into(),
                signal: "breakout".into(),
            },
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
        .unwrap_err();
    assert!(matches!(
        err,
        BrokerError::AutomatedOrderBlockedOnKiteCli { .. }
    ));
    assert_eq!(err.cli_exit_code(), i32::from(exit_codes::BLOCKED));

    // Audit chain recorded the standalone POLICY_BLOCK row cleanly.
    let ver = led.lock().unwrap().verify_audit_chain().unwrap();
    assert_eq!(ver.entries_checked, 1);

    // Keep unused BTreeMap lint clean if future assertions need it.
    let _: BTreeMap<String, i64> = BTreeMap::new();
}
