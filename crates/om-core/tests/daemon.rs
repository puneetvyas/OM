//! End-to-end Phase 1D-1 integration tests for `om-core`:
//! - `0600` Unix domain socket IPC, `schema_version` enforcement, zero secret leakage (`SEC-1`, `CLI-7`)
//! - Off-path `MarketHistoryStore` fault isolation & production backend guard (`ADR-23`)
//! - Binary Kite WS frame decoding -> dual-clock staleness -> off-path history query
//! - WS-Buffer-First reconciliation: Tier-1 `client_tag` match + `cancel_requested` latch (`ADR-08`, `ADR-10`),
//!   Empty-DB Cold Boot `HALTED` + external order import (`ADR-13`), and buffered WS postback drain (`ADR-09`)

use chrono::{Duration, TimeZone, Utc};
use om_broker::{
    BrokerAdapter, MarketCalendar, MarketTick, PlaceOrderRequest, TickFreshness, TickMode,
};
use om_core::{
    spawn_account_actor, AccountActorConfig, CoreRouter, IpcServer, MarketHistoryBackendConfig,
    MarketHub, OffPathHistorySink,
};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Exchange, Instrument, Money, OmConfig, Order,
    OrderEvent, OrderRole, OrderSource, OrderState, OrderType, Price, Product, Side, TradingMode,
    Validity,
};
use om_ipc::{send_ipc_request, IpcCommand, IpcRequest, PlaceOrderParams, IPC_SCHEMA_VERSION};
use om_market_history::{
    InMemoryMarketHistoryStore, MarketHistoryError, MarketHistoryStore, TickQuery, TimeRange,
};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, FileAuditAnchor, InMemoryAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

fn test_config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).expect("defaults.toml")
}

fn test_infy_instrument() -> Instrument {
    Instrument {
        instrument_token: 408065,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        name: Some("INFOSYS".into()),
        instrument_type: "EQ".into(),
        segment: "NSE".into(),
        expiry: None,
        strike: None,
        lot_size: 1,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    }
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from("/tmp").join(format!("om-{tag}-{short}"));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

fn open_seeded_ledger(dir: &Path, account_id: &str) -> Ledger {
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let secret = SecretString::new("SUPER_SECRET_AUDIT_KEY_DO_NOT_LEAK_12345".to_string());
    let mut ledger = Ledger::open(
        &db_path,
        secret,
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .expect("open ledger");
    let now = Utc::now();
    ledger
        .upsert_account(&AccountRecord {
            account_id: account_id.into(),
            label: "Paper Test".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .expect("seed account");
    ledger
}

/// Builds a 44-byte Kite Connect v3 binary Quote packet for one token.
fn encode_kite_44b_quote_frame(token: u32, last_price_paise: i32, volume: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + 2 + 44);
    frame.extend_from_slice(&1u16.to_be_bytes()); // 1 packet
    frame.extend_from_slice(&44u16.to_be_bytes()); // 44-byte Quote packet
    frame.extend_from_slice(&token.to_be_bytes()); // 0..4 token
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 4..8 ltp
    frame.extend_from_slice(&10u32.to_be_bytes()); // 8..12 ltq
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 12..16 avg price
    frame.extend_from_slice(&volume.to_be_bytes()); // 16..20 volume
    frame.extend_from_slice(&500u32.to_be_bytes()); // 20..24 buy qty
    frame.extend_from_slice(&400u32.to_be_bytes()); // 24..28 sell qty
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 28..32 open
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 32..36 high
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 36..40 low
    frame.extend_from_slice(&last_price_paise.to_be_bytes()); // 40..44 close
    frame
}

#[test]
fn adr23_production_backend_refuses_silent_in_memory_fallback() {
    assert!(MarketHistoryBackendConfig::InMemory
        .validate_for_production()
        .is_err());
    assert!(MarketHistoryBackendConfig::DuckDbParquet {
        data_dir: PathBuf::from("/tmp/om-market-data"),
    }
    .validate_for_production()
    .is_ok());
}

#[tokio::test]
async fn ipc_socket_is_0600_schema_validated_zero_secrets_and_history_fault_isolated() {
    let dir = make_temp_dir("ipc-fault");
    let sock_path = dir.join("core.sock");
    let account_id = "ACC-PAPER-1";

    let mem_store = Arc::new(InMemoryMarketHistoryStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(
        Arc::clone(&mem_store) as Arc<dyn MarketHistoryStore>,
        64,
    ));

    let hub = Arc::new(MarketHub::new(
        5,
        MarketCalendar::default(),
        Some(Arc::clone(&sink)),
    ));
    hub.load_instruments(vec![test_infy_instrument()], Some(Utc::now().date_naive()));

    let ledger = open_seeded_ledger(&dir, account_id);
    let now = Utc::now();
    let paper = Arc::new(PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital(account_id, Money::from_str_exact("1000000.00").unwrap()),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));

    let paper_tick = Arc::clone(&paper);
    let hub_tick = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |tick| {
        if let Some(inst) = hub_tick.find_instrument_by_token(tick.instrument_token) {
            let _ = paper_tick.on_market_tick(inst.exchange, &inst.tradingsymbol, tick.clone());
        }
    }));

    let (actor_guard, boot_report) = spawn_account_actor(
        AccountActorConfig::paper_default(account_id, test_config()),
        ledger,
        paper,
        Arc::clone(&hub),
        Some(Arc::clone(&sink)),
    )
    .expect("spawn actor");
    assert!(!boot_report.cold_boot_halted);

    let mut router = CoreRouter::new(Arc::clone(&hub), Some(Arc::clone(&sink)));
    router.register_actor(actor_guard.handle());
    let router = Arc::new(router);

    // Verify SEC-1 socket bind enforces strictly 0600 permissions (owner read/write only).
    let server = IpcServer::bind(&sock_path, Arc::clone(&router)).expect("bind socket");
    let mode = std::fs::metadata(&sock_path)
        .expect("sock stat")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "core.sock must be mode 0600");
    drop(server);

    // 1. Ingest a real 44B Kite binary Quote frame (INFY @ 1500.00) -> stored off-path!
    let frame = encode_kite_44b_quote_frame(408065, 150_000, 12_345);
    let t_tick = Utc::now();
    let summary = hub
        .ingest_binary_frame(&frame, t_tick, Instant::now())
        .expect("binary frame parse");
    assert_eq!(summary.ticks_ingested, 1);
    sink.flush_blocking().expect("flush ok");

    // Verify HistoryTicks query returns the exact 1500.00 tick!
    let hist_resp = router
        .dispatch(IpcRequest::new(IpcCommand::HistoryTicks {
            instrument_token: 408065,
            from_utc: t_tick - Duration::seconds(5),
            to_utc: t_tick + Duration::seconds(5),
            limit: Some(10),
        }))
        .await;
    assert!(hist_resp.ok);
    assert_eq!(hist_resp.data.as_ref().unwrap()["count"], 1);

    // 2. Inject a hard failure in MarketHistoryStore: live ticks & orders MUST NOT block or fail!
    mem_store.set_fault(Some(MarketHistoryError::Unavailable(
        "simulated analytical disk stall".into(),
    )));
    let frame2 = encode_kite_44b_quote_frame(408065, 150_100, 12_400);
    hub.ingest_binary_frame(&frame2, Utc::now(), Instant::now())
        .expect("ingest still succeeds under history fault");
    let _ = sink.flush_blocking();

    // Place a real confirmed order while history store is broken -> must succeed cleanly!
    let order_resp = router
        .dispatch(IpcRequest::new(IpcCommand::OrderPlace(Box::new(
            PlaceOrderParams {
                account_id: account_id.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::CNC,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1501.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::Entry,
                request_id: Some("req-fault-isolated-1".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("testing off-path isolation".into()),
            },
        ))))
        .await;
    assert!(
        order_resp.ok,
        "order execution must not fail when history store is down: {order_resp:?}"
    );
    assert_eq!(order_resp.exit_code, 0);

    // Verify Doctor surfaces the write error without leaking any secret.
    let doctor_resp = router
        .dispatch(IpcRequest::new(IpcCommand::Doctor {
            account_id: account_id.into(),
            mode: TradingMode::Paper,
        }))
        .await;
    assert!(doctor_resp.ok);
    let doctor_str = serde_json::to_string(&doctor_resp).unwrap();
    assert!(
        !doctor_str.contains("SUPER_SECRET_AUDIT_KEY"),
        "IPC response must NEVER contain secrets (CLI-7)"
    );
    assert!(
        doctor_resp.data.as_ref().unwrap()["history_sink"]["write_errors"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "doctor must surface off-path history write errors"
    );

    // 3. Verify wrong schema_version returns exit_code 2.
    let mut bad_req = IpcRequest::new(IpcCommand::Ping);
    bad_req.schema_version = IPC_SCHEMA_VERSION + 99;
    let bad_ver_resp = router.dispatch(bad_req).await;
    assert!(!bad_ver_resp.ok);
    assert_eq!(bad_ver_resp.exit_code, 2);

    // 4. Verify dual-clock staleness catches simulated macOS sleep (wall clock +1h, Instant +1s).
    let open_utc = Utc.with_ymd_and_hms(2026, 7, 15, 5, 0, 0).unwrap(); // 10:30 IST
    let t0_mono = Instant::now();
    let hub_sleep = MarketHub::new(5, MarketCalendar::default(), None);
    hub_sleep.load_instruments(vec![test_infy_instrument()], Some(open_utc.date_naive()));
    hub_sleep.ingest_tick(
        MarketTick {
            instrument_token: 408065,
            mode: TickMode::Ltp,
            tradable: true,
            last_price: Price::from_str_exact("1500.00").unwrap(),
            last_traded_qty: None,
            average_traded_price: None,
            volume_traded: None,
            total_buy_qty: None,
            total_sell_qty: None,
            open: None,
            high: None,
            low: None,
            close: None,
            oi: None,
            oi_day_high: None,
            oi_day_low: None,
            last_trade_time_utc: None,
            exchange_timestamp_utc: None,
            depth_buy: Vec::new(),
            depth_sell: Vec::new(),
            received_utc: open_utc,
        },
        t0_mono,
    );
    let snap_fresh = hub_sleep.risk_market_snapshot(
        Exchange::NSE,
        "INFY",
        open_utc + Duration::seconds(2),
        t0_mono + StdDuration::from_secs(2),
    );
    assert_eq!(snap_fresh.tick_freshness, TickFreshness::Fresh);
    let snap_sleep = hub_sleep.risk_market_snapshot(
        Exchange::NSE,
        "INFY",
        open_utc + Duration::hours(1),
        t0_mono + StdDuration::from_secs(1),
    );
    assert_eq!(
        snap_sleep.tick_freshness,
        TickFreshness::Stale,
        "dual-clock staleness must detect macOS sleep jump"
    );

    actor_guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[ignore = "requires Unix domain socket connect outside sandbox"]
async fn real_unix_domain_socket_round_trip_0600() {
    let dir = make_temp_dir("real-sock");
    let sock_path = dir.join("core.sock");
    let hub = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
    let router = Arc::new(CoreRouter::new(hub, None));
    let server = IpcServer::bind(&sock_path, router).expect("bind socket");
    let (tx, rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        let _ = server.serve(rx).await;
    });
    let sock_c = sock_path.clone();
    let resp = tokio::task::spawn_blocking(move || {
        send_ipc_request(
            &sock_c,
            &IpcRequest::new(IpcCommand::Ping),
            StdDuration::from_secs(5),
        )
    })
    .await
    .unwrap()
    .expect("ping over real Unix socket");
    assert!(resp.ok);
    assert_eq!(resp.exit_code, 0);
    let _ = tx.send(true);
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn startup_reconciliation_handles_empty_db_cold_boot_and_tier1_latched_cancel() {
    let dir1 = make_temp_dir("cold-boot");
    let account_id = "ACC-COLD";
    let now = Utc::now();

    // Case 1: Empty-DB Cold Boot (ADR-13) — broker already has a resting order while SQLite has 0 orders.
    let paper = Arc::new(PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital(account_id, Money::from_str_exact("1000000.00").unwrap()),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    // Seed a resting broker order placed outside OM (e.g. Kite web/mobile).
    let ext_ack = paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: om_domain::ClientTag::parse("EXTWEB12345").unwrap(),
            source: OrderSource::External,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 5,
            price: Some(Price::from_str_exact("1400.00").unwrap()),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .expect("seed external broker order");

    let ledger = open_seeded_ledger(&dir1, account_id);
    let hub = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
    hub.load_instruments(vec![test_infy_instrument()], Some(now.date_naive()));

    let (actor_guard, boot_report) = spawn_account_actor(
        AccountActorConfig::paper_default(account_id, test_config()),
        ledger,
        paper,
        Arc::clone(&hub),
        None,
    )
    .expect("spawn cold-boot actor");

    assert!(
        boot_report.cold_boot_halted,
        "empty local DB with live broker orders must trigger ADR-13 cold-boot halt"
    );
    assert!(boot_report
        .external_orders_imported
        .contains(&ext_ack.broker_order_id));
    assert!(boot_report.auto_halt_triggered.is_some());

    // Confirm RiskStatus shows is_halted == true.
    let status_resp = actor_guard
        .handle()
        .execute(
            "cold-status".into(),
            IpcCommand::RiskStatus {
                account_id: account_id.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert_eq!(status_resp.data.unwrap()["is_halted"], true);
    actor_guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir1);

    // Case 2: Crash-boot Submitting + persisted `cancel_requested = true` -> Tier-1 match + auto-cancel + WS postback drain!
    let dir2 = make_temp_dir("tier1-latch");
    let account2 = "ACC-LATCH";
    let mut ledger2 = Ledger::open_in_memory(
        SecretString::new("test-hmac-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger2
        .upsert_account(&AccountRecord {
            account_id: account2.into(),
            label: "Latch Test".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();

    // Create a local order stuck in Submitting with cancel_requested = true (crashed mid-HTTP!).
    let mut ord = Order::new_draft(
        account2,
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
        Some(Price::from_str_exact("1450.00").unwrap()),
        None,
        None,
        Some("req-crash-latch".into()),
        None,
        now,
    )
    .unwrap();
    let tag = ord.client_tag.clone();
    let oid = ord.internal_id;
    ledger2
        .save_order_transition(&mut ord, None, "Draft", "{}", now)
        .unwrap();
    ord.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    ledger2
        .save_order_transition(&mut ord, Some(OrderState::Draft), "RiskCheck", "{}", now)
        .unwrap();
    ord.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
    ledger2
        .save_order_transition(
            &mut ord,
            Some(OrderState::RiskCheck),
            "Submitting",
            "{}",
            now,
        )
        .unwrap();
    // User clicked cancel while still in Submitting (latches cancel_requested = true).
    ord.apply(OrderEvent::RequestCancel, now).unwrap();
    assert!(ord.cancel_requested);
    ledger2
        .save_order_transition(
            &mut ord,
            Some(OrderState::Submitting),
            "LatchCancel",
            "{}",
            now,
        )
        .unwrap();

    // Meanwhile the broker DID accept that exact order with `tag`!
    let paper2 = Arc::new(PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital(account2, Money::from_str_exact("1000000.00").unwrap()),
        now,
    ));
    paper2.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    let broker_ack = paper2
        .place_order(&PlaceOrderRequest {
            internal_id: oid,
            client_tag: tag.clone(),
            source: OrderSource::Cli,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(Price::from_str_exact("1450.00").unwrap()),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .expect("broker actually accepted order before crash");

    let hub2 = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
    hub2.load_instruments(vec![test_infy_instrument()], Some(now.date_naive()));
    // Pre-buffer a WS postback BEFORE startup reconcile runs to verify WS-Buffer-First drain!
    hub2.start_postback_buffering();
    hub2.push_order_postback(BrokerOrderSnapshot {
        broker_order_id: broker_ack.broker_order_id.clone(),
        parent_order_id: None,
        tag: Some(tag.as_str().to_string()),
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::CNC,
        order_type: OrderType::Limit,
        quantity: 10,
        filled_quantity: 0,
        price: Some(Price::from_str_exact("1450.00").unwrap()),
        trigger_price: None,
        status: BrokerOrderStatus::Open,
        status_message: None,
        order_timestamp_utc: now,
    });

    let (actor_guard2, boot_report2) = spawn_account_actor(
        AccountActorConfig::paper_default(account2, test_config()),
        ledger2,
        paper2,
        Arc::clone(&hub2),
        None,
    )
    .expect("spawn tier1 actor");

    assert!(!boot_report2.cold_boot_halted);
    assert_eq!(boot_report2.matched_unknown_tier1, vec![oid]);
    assert_eq!(
        boot_report2.cancel_latches_fired,
        vec![oid],
        "persisted cancel_requested latch must fire immediately after Tier-1 match (ADR-08)"
    );
    assert_eq!(boot_report2.ws_postbacks_drained, 1);

    // Check order is now pending_cancel or NotFilled with broker_order_id bound!
    let show_resp = actor_guard2
        .handle()
        .execute(
            "show-latched".into(),
            IpcCommand::OrderShow {
                account_id: account2.into(),
                mode: TradingMode::Paper,
                internal_id: oid,
            },
        )
        .await;
    assert!(show_resp.ok);
    let shown = &show_resp.data.unwrap()["order"];
    assert_eq!(shown["broker_order_id"], broker_ack.broker_order_id);

    actor_guard2.shutdown();
    let _ = std::fs::remove_dir_all(&dir2);
    // Keep TickQuery & TimeRange imported for compile-time verification of history contract.
    let _ = (TickQuery {
        instrument_token: 1,
        range: TimeRange::new(now, now).unwrap(),
        limit: None,
    },);
}

#[test]
fn history_flush_reports_prior_append_failure_once_and_writer_recovers() {
    let store = Arc::new(InMemoryMarketHistoryStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(store.clone(), 16));
    let hub = MarketHub::new(5, MarketCalendar::default(), Some(sink.clone()));
    hub.load_instruments(vec![test_infy_instrument()], Some(Utc::now().date_naive()));
    store.set_fault(Some(MarketHistoryError::Unavailable("disk offline".into())));
    let ingest = || {
        hub.ingest_binary_frame(
            &encode_kite_44b_quote_frame(408065, 150_100, 12_400),
            Utc::now(),
            Instant::now(),
        )
        .unwrap()
    };
    ingest();
    let error = sink.flush_blocking().expect_err("a queued write failed");
    assert!(error.contains("disk offline"), "{error}");
    store.set_fault(None);
    ingest();
    sink.flush_blocking().unwrap();
    assert_eq!(sink.health().write_errors, 1);
    assert_eq!(sink.health().store.total_ticks, 1);
}

#[tokio::test]
async fn ipc_extensions_are_backwards_compatible_and_support_batch_quotes_and_gap_candles() {
    use chrono::NaiveDate;
    use om_market_history::{CandleInterval, CandleRecord};

    // 1. Legacy JSON payloads omitting new optional fields deserialize cleanly.
    let legacy_search: IpcCommand = serde_json::from_value(serde_json::json!({
        "op": "instruments_search",
        "query": "NIFTY",
        "exchange": "NFO",
        "instrument_type": "CE",
        "limit": 10
    }))
    .expect("legacy InstrumentsSearch JSON must deserialize");
    match legacy_search {
        IpcCommand::InstrumentsSearch { expiry, strike, .. } => {
            assert_eq!(expiry, None);
            assert_eq!(strike, None);
        }
        _ => unreachable!(),
    }

    let t0 = Utc.with_ymd_and_hms(2026, 7, 15, 4, 0, 0).unwrap();
    let legacy_candles: IpcCommand = serde_json::from_value(serde_json::json!({
        "op": "history_candles",
        "instrument_token": 408065,
        "interval": "Minute1",
        "from_utc": t0.to_rfc3339(),
        "to_utc": (t0 + Duration::minutes(10)).to_rfc3339(),
        "limit": 20
    }))
    .expect("legacy HistoryCandles JSON must deserialize");
    match legacy_candles {
        IpcCommand::HistoryCandles {
            include_incomplete, ..
        } => {
            assert!(!include_incomplete);
        }
        _ => unreachable!(),
    }

    // 2. Seed instruments (EQ + NFO CE + NFO PE) and incomplete/complete candles.
    let mem_store = Arc::new(InMemoryMarketHistoryStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(
        Arc::clone(&mem_store) as Arc<dyn MarketHistoryStore>,
        32,
    ));
    let hub = Arc::new(MarketHub::new(
        5,
        MarketCalendar::default(),
        Some(Arc::clone(&sink)),
    ));
    let exp = NaiveDate::from_ymd_opt(2027, 1, 28).unwrap();
    let opt_ce = Instrument {
        instrument_token: 555001,
        exchange: Exchange::NFO,
        tradingsymbol: "NIFTY27JAN25000CE".into(),
        name: Some("NIFTY".into()),
        instrument_type: "CE".into(),
        segment: "NFO-OPT".into(),
        expiry: Some(exp),
        strike: Some(Decimal::from(25000)),
        lot_size: 65,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    };
    let opt_pe = Instrument {
        instrument_token: 555002,
        exchange: Exchange::NFO,
        tradingsymbol: "NIFTY27JAN25000PE".into(),
        name: Some("NIFTY".into()),
        instrument_type: "PE".into(),
        segment: "NFO-OPT".into(),
        expiry: Some(exp),
        strike: Some(Decimal::from(25000)),
        lot_size: 65,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    };
    hub.load_instruments(
        vec![test_infy_instrument(), opt_ce, opt_pe],
        Some(Utc::now().date_naive()),
    );
    hub.ingest_binary_frame(
        &encode_kite_44b_quote_frame(408065, 150_000, 100),
        Utc::now(),
        Instant::now(),
    )
    .unwrap();

    mem_store
        .upsert_candles(&[
            CandleRecord {
                instrument_token: 408065,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                interval: CandleInterval::Minute1,
                interval_start_utc: t0,
                open: Price::from_str_exact("1500.00").unwrap(),
                high: Price::from_str_exact("1505.00").unwrap(),
                low: Price::from_str_exact("1498.00").unwrap(),
                close: Price::from_str_exact("1502.00").unwrap(),
                volume: 100,
                oi: None,
                is_complete: true,
                revision: 0,
            },
            CandleRecord {
                instrument_token: 408065,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                interval: CandleInterval::Minute1,
                interval_start_utc: t0 + Duration::minutes(1),
                open: Price::from_str_exact("1502.00").unwrap(),
                high: Price::from_str_exact("1504.00").unwrap(),
                low: Price::from_str_exact("1501.00").unwrap(),
                close: Price::from_str_exact("1503.00").unwrap(),
                volume: 50,
                oi: None,
                is_complete: false,
                revision: 0,
            },
        ])
        .unwrap();

    let router = CoreRouter::new(hub, Some(sink));

    // 3. InstrumentsSearch filters by expiry + strike + instrument_type.
    let search = router
        .dispatch(IpcRequest::new(IpcCommand::InstrumentsSearch {
            query: "NIFTY".into(),
            exchange: Some(Exchange::NFO),
            instrument_type: Some("CE".into()),
            expiry: Some(exp),
            strike: Some(Decimal::from(25000)),
            limit: 10,
        }))
        .await;
    assert!(search.ok);
    assert_eq!(search.data.as_ref().unwrap()["count"], 1);
    assert_eq!(
        search.data.as_ref().unwrap()["instruments"][0]["tradingsymbol"],
        "NIFTY27JAN25000CE"
    );

    // 4. QuotesBatch returns mixed quotes + missing, and rejects empty / > 200.
    let batch = router
        .dispatch(IpcRequest::new(IpcCommand::QuotesBatch {
            instruments: vec![
                (Exchange::NSE, "INFY".into()),
                (Exchange::NSE, "MISSING".into()),
            ],
            include_depth: false,
        }))
        .await;
    assert!(batch.ok);
    assert_eq!(
        batch.data.as_ref().unwrap()["quotes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(batch.data.as_ref().unwrap()["missing"][0], "NSE:MISSING");

    let too_big = router
        .dispatch(IpcRequest::new(IpcCommand::QuotesBatch {
            instruments: (0..201).map(|i| (Exchange::NSE, format!("S{i}"))).collect(),
            include_depth: false,
        }))
        .await;
    assert!(!too_big.ok);
    assert_eq!(too_big.exit_code, om_ipc::exit_codes::INVALID_INPUT);

    let empty = router
        .dispatch(IpcRequest::new(IpcCommand::QuotesBatch {
            instruments: vec![],
            include_depth: false,
        }))
        .await;
    assert!(!empty.ok);
    assert_eq!(empty.exit_code, om_ipc::exit_codes::INVALID_INPUT);

    // 5. HistoryCandles respects include_incomplete.
    let complete_only = router
        .dispatch(IpcRequest::new(IpcCommand::HistoryCandles {
            instrument_token: 408065,
            interval: CandleInterval::Minute1,
            from_utc: t0 - Duration::minutes(1),
            to_utc: t0 + Duration::minutes(5),
            limit: None,
            include_incomplete: false,
        }))
        .await;
    assert!(complete_only.ok);
    assert_eq!(complete_only.data.as_ref().unwrap()["count"], 1);

    let with_gaps = router
        .dispatch(IpcRequest::new(IpcCommand::HistoryCandles {
            instrument_token: 408065,
            interval: CandleInterval::Minute1,
            from_utc: t0 - Duration::minutes(1),
            to_utc: t0 + Duration::minutes(5),
            limit: None,
            include_incomplete: true,
        }))
        .await;
    assert!(with_gaps.ok);
    assert_eq!(with_gaps.data.as_ref().unwrap()["count"], 2);
}

#[test]
fn low_priority_watchlist_subscription_cannot_downgrade_or_evict_open_order_symbol() {
    use om_broker::SubscriptionPriority;

    let hub = MarketHub::new(5, MarketCalendar::default(), None).with_max_subscriptions(1);
    let second = Instrument {
        instrument_token: 738561,
        exchange: Exchange::NSE,
        tradingsymbol: "RELIANCE".into(),
        name: Some("RELIANCE".into()),
        instrument_type: "EQ".into(),
        segment: "NSE".into(),
        expiry: None,
        strike: None,
        lot_size: 1,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    };
    hub.load_instruments(
        vec![test_infy_instrument(), second],
        Some(Utc::now().date_naive()),
    );

    hub.subscribe(
        Exchange::NSE,
        "INFY",
        SubscriptionPriority::OpenPositionOrOrder,
    );
    // Repeated lower-priority Watchlist subscribe on INFY + another symbol at cap=1 must keep INFY.
    hub.subscribe(Exchange::NSE, "INFY", SubscriptionPriority::Watchlist);
    hub.subscribe(Exchange::NSE, "RELIANCE", SubscriptionPriority::Watchlist);

    let tokens = hub.watch_subscriptions().borrow().clone();
    assert!(
        tokens.contains(&408065),
        "open-order symbol INFY must not be evicted"
    );
    assert!(
        !tokens.contains(&738561),
        "lower-priority RELIANCE must stay dropped at cap=1"
    );
}
