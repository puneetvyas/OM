//! Failures that could cost money: lost replies, stale reads, two daemons, unsaved fills.

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use om_broker::{
    ist_offset, BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerExecutionUpdate,
    BrokerTradeSnapshot, CancelOrderRequest, FetchBatch, HoldingSnapshot, MarginQuery,
    MarginsSnapshot, MarketCalendar, MarketTick, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionEntry, PositionsFetchResult, PositionsSnapshot,
    SessionInfo, TickMode,
};
use om_core::{
    apply_broker_snapshot_to_order, default_contract_multiplier, detect_position_mismatches,
    next_ws_backoff, read_bounded_line, spawn_account_actor, AccountActorConfig, BoundedLineError,
    CandleInterval, CoreRouter, ExclusiveFileLock, IpcServer, MarketHub, OffPathHistorySink,
};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Exchange, Instrument, Money, OmConfig, Order,
    OrderEvent, OrderRole, OrderSource, OrderState, OrderType, Price, Product, Side, TradingMode,
    TransitionOutcome, Validity,
};
use om_ipc::{IpcCommand, PlaceOrderParams};
use om_market_history::{
    CandleQuery, InMemoryMarketHistoryStore, MarketHistoryStore, TickQuery, TimeRange,
};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

fn test_config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).expect("defaults.toml")
}

/// Calendar with NSE open all day today and tomorrow IST so tests pass after 15:30 IST and on weekends.
fn open_test_calendar(now_utc: DateTime<Utc>) -> MarketCalendar {
    let mut cal = MarketCalendar::default();
    let today = now_utc.with_timezone(&ist_offset()).date_naive();
    let last = NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
    for date in today.iter_days().take(2) {
        cal.holidays.remove(&(Exchange::NSE, date));
        cal.add_special_session(Exchange::NSE, date, NaiveTime::MIN, last);
    }
    cal
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from("/tmp").join(format!("om-r1-{tag}-{short}"));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

fn infy_inst() -> Instrument {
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

fn open_seeded_ledger(dir: &Path, account_id: &str, bod_capital: &str) -> Ledger {
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let mut ledger = Ledger::open(
        &db_path,
        SecretString::new("r1-test-hmac-key"),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .expect("open ledger");
    let now = Utc::now();
    ledger
        .upsert_account(&AccountRecord {
            account_id: account_id.into(),
            label: "R1 Test".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact(bod_capital).unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .expect("seed account");
    ledger
}

fn make_tick(token: u64, price: &str, ts_utc: DateTime<Utc>) -> MarketTick {
    let p = Price::from_str_exact(price).unwrap();
    MarketTick {
        instrument_token: token,
        mode: TickMode::Quote,
        tradable: true,
        last_price: p,
        last_traded_qty: Some(10),
        average_traded_price: Some(p),
        volume_traded: Some(10_000),
        total_buy_qty: Some(500),
        total_sell_qty: Some(500),
        open: Some(p),
        high: Some(p),
        low: Some(p),
        close: Some(p),
        oi: None,
        oi_day_high: None,
        oi_day_low: None,
        last_trade_time_utc: Some(ts_utc),
        exchange_timestamp_utc: Some(ts_utc),
        depth_buy: Vec::new(),
        depth_sell: Vec::new(),
        received_utc: ts_utc,
    }
}

/// Fault-injecting wrapper around `PaperBrokerAdapter` for testing broker errors, delays,
/// and position mismatches deterministically.
struct FaultableBroker {
    inner: Arc<PaperBrokerAdapter>,
    fail_positions: AtomicBool,
    fail_orders: AtomicBool,
    delay_reads_ms: AtomicU64,
    override_positions: Mutex<Option<Vec<PositionEntry>>>,
    defer_cancels: AtomicBool,
}

impl FaultableBroker {
    fn new(inner: Arc<PaperBrokerAdapter>) -> Self {
        Self {
            inner,
            fail_positions: AtomicBool::new(false),
            fail_orders: AtomicBool::new(false),
            delay_reads_ms: AtomicU64::new(0),
            override_positions: Mutex::new(None),
            defer_cancels: AtomicBool::new(false),
        }
    }

    fn maybe_sleep(&self) {
        let ms = self.delay_reads_ms.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(StdDuration::from_millis(ms));
        }
    }
}

impl BrokerAdapter for FaultableBroker {
    fn kind(&self) -> BrokerAdapterKind {
        self.inner.kind()
    }

    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        self.inner.session_info(now_utc)
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        self.inner.place_order(req)
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.inner.modify_order(req)
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        if self.defer_cancels.load(Ordering::Relaxed) {
            // Accept cancel request asynchronously without closing immediately (simulates exchange delay).
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: false,
            });
        }
        self.inner.cancel_order(req)
    }

    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        self.maybe_sleep();
        if self.fail_orders.load(Ordering::Relaxed) {
            return Err(BrokerError::Connectivity(
                "simulated fetch_orders error".into(),
            ));
        }
        self.inner.fetch_orders()
    }

    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        self.maybe_sleep();
        self.inner.fetch_trades()
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        self.maybe_sleep();
        if self.fail_positions.load(Ordering::Relaxed) {
            return Err(BrokerError::Connectivity(
                "simulated fetch_positions error".into(),
            ));
        }
        if let Some(custom) = self.override_positions.lock().unwrap().clone() {
            return Ok(PositionsFetchResult {
                positions: PositionsSnapshot {
                    net: custom.clone(),
                    day: custom,
                    fetched_utc: now_utc,
                },
                unsupported: Vec::new(),
            });
        }
        self.inner.fetch_positions(now_utc)
    }

    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        self.maybe_sleep();
        self.inner.fetch_holdings()
    }

    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        self.maybe_sleep();
        self.inner.fetch_margins(now_utc)
    }

    fn drain_execution_updates(&self) -> Vec<BrokerExecutionUpdate> {
        self.inner.drain_execution_updates()
    }

    fn estimate_margin(&self, query: &MarginQuery<'_>) -> Option<Money> {
        self.inner.estimate_margin(query)
    }
}

#[tokio::test]
async fn flatten_continues_after_cancel_barrier_clears_via_actor_tick() {
    let dir = make_temp_dir("p01-flatten");
    let account = "ACC-P01";
    let now = Utc::now();
    let ledger = open_seeded_ledger(&dir, account, "1000000.00");
    let calendar = open_test_calendar(now);
    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    hub.load_instruments(vec![infy_inst()], Some(now.date_naive()));

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    let paper_tick = Arc::clone(&paper);
    let hub_tick = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |t| {
        if let Some(inst) = hub_tick.find_instrument_by_token(t.instrument_token) {
            let _ = paper_tick.on_market_tick(inst.exchange, &inst.tradingsymbol, t.clone());
        }
    }));

    // Seed live quote at 1500.00 (with open market hours or Paper fills immediately on matching limit).
    hub.ingest_tick(make_tick(408065, "1500.00", Utc::now()), Instant::now());

    let broker = Arc::new(FaultableBroker::new(Arc::clone(&paper)));
    let cfg = AccountActorConfig {
        tick_interval_ms: 25,
        calendar,
        ..AccountActorConfig::paper_default(account, test_config())
    };

    let (guard, _) = spawn_account_actor(
        cfg,
        ledger,
        Arc::clone(&broker) as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .expect("spawn actor");
    let handle = guard.handle();

    // 1. Buy 10 INFY @ 1500.00 (fills immediately -> long 10).
    let buy_resp = handle
        .execute(
            "buy".into(),
            IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                account_id: account.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1500.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::Entry,
                request_id: Some("p01-buy".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("p01".into()),
            })),
        )
        .await;
    assert!(buy_resp.ok, "buy failed: {buy_resp:?}");

    // 2. Place a resting protective exit sell @ 1520.00 (remains live on book).
    let exit_resp = handle
        .execute(
            "exit".into(),
            IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                account_id: account.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Sell,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1520.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::ExitOrStop,
                request_id: Some("p01-exit".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("p01".into()),
            })),
        )
        .await;
    assert!(exit_resp.ok, "exit failed: {exit_resp:?}");
    let exit_bid = exit_resp.data.as_ref().unwrap()["broker_order_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. Make broker defer the cancel ack so Flatten leg starts in `WaitingForCancels`!
    broker.defer_cancels.store(true, Ordering::Relaxed);
    let flat_resp = handle
        .execute(
            "flat".into(),
            IpcCommand::RiskFlatten {
                account_id: account.into(),
                mode: TradingMode::Paper,
                confirm: true,
                note: Some("p01 flatten".into()),
                symbols: None,
                bounded_limit_prices: None,
            },
        )
        .await;
    assert!(flat_resp.ok, "flatten init failed: {flat_resp:?}");
    assert_eq!(flat_resp.data.as_ref().unwrap()["status"], "Active");

    // 4. Now cancel actually completes at broker and arrives via WS postback!
    broker.defer_cancels.store(false, Ordering::Relaxed);
    let _ = paper.cancel_order(&CancelOrderRequest {
        internal_id: None,
        broker_order_id: exit_bid.clone(),
        source: OrderSource::Cli,
        confirm: true,
    });
    hub.push_order_postback(BrokerOrderSnapshot {
        broker_order_id: exit_bid,
        parent_order_id: None,
        tag: None,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Sell,
        product: Product::MIS,
        order_type: OrderType::Limit,
        quantity: 10,
        filled_quantity: 0,
        price: Some(Price::from_str_exact("1520.00").unwrap()),
        trigger_price: None,
        status: BrokerOrderStatus::Cancelled,
        status_message: Some("cancelled".into()),
        order_timestamp_utc: Utc::now(),
    });
    // Refresh tick so Market close order has a fresh price & fills!
    hub.ingest_tick(make_tick(408065, "1500.00", Utc::now()), Instant::now());

    // 5. Wait up to 1s: actor `tick()` MUST automatically drive the waiting leg to flat & Completed!
    let mut flat_done = false;
    for _ in 0..30 {
        tokio::time::sleep(StdDuration::from_millis(30)).await;
        let pos_resp = handle
            .execute(
                "pos".into(),
                IpcCommand::Positions {
                    account_id: account.into(),
                    mode: TradingMode::Paper,
                },
            )
            .await;
        let net = pos_resp.data.unwrap()["net"].as_array().unwrap().clone();
        let infy_qty: i64 = net
            .iter()
            .filter(|p| p["tradingsymbol"] == "INFY")
            .map(|p| p["quantity"].as_i64().unwrap_or(0))
            .sum();
        let status_resp = handle
            .execute(
                "rs".into(),
                IpcCommand::RiskStatus {
                    account_id: account.into(),
                    mode: TradingMode::Paper,
                },
            )
            .await;
        let active_flattens = status_resp.data.unwrap()["active_flatten_sessions"]
            .as_array()
            .unwrap()
            .len();
        if infy_qty == 0 && active_flattens == 0 {
            flat_done = true;
            break;
        }
    }
    let last_orders = handle
        .execute(
            "dbg-orders".into(),
            IpcCommand::OrderList {
                account_id: account.into(),
                mode: TradingMode::Paper,
                open_only: false,
                limit: 20,
            },
        )
        .await;
    let last_rs = handle
        .execute(
            "dbg-rs".into(),
            IpcCommand::RiskStatus {
                account_id: account.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert!(
        flat_done,
        "Flatten leg that waited on cancel barrier must auto-submit close and reach flat!\norders={last_orders:?}\nrisk_status={last_rs:?}"
    );

    guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_position_fetch_while_halted_refuses_order_fail_closed() {
    let dir = make_temp_dir("p02-stale-pos");
    let account = "ACC-P02";
    let now = Utc::now();
    let ledger = open_seeded_ledger(&dir, account, "1000000.00");
    let calendar = open_test_calendar(now);
    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    hub.load_instruments(vec![infy_inst()], Some(now.date_naive()));

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    let paper_tick = Arc::clone(&paper);
    let hub_tick = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |t| {
        if let Some(inst) = hub_tick.find_instrument_by_token(t.instrument_token) {
            let _ = paper_tick.on_market_tick(inst.exchange, &inst.tradingsymbol, t.clone());
        }
    }));
    hub.ingest_tick(make_tick(408065, "1500.00", Utc::now()), Instant::now());

    let broker = Arc::new(FaultableBroker::new(Arc::clone(&paper)));
    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            ..AccountActorConfig::paper_default(account, test_config())
        },
        ledger,
        Arc::clone(&broker) as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .expect("spawn actor");
    let handle = guard.handle();

    // Buy 10 INFY -> long 10.
    let buy = handle
        .execute(
            "buy".into(),
            IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                account_id: account.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1500.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::Entry,
                request_id: Some("p02-buy".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("p02".into()),
            })),
        )
        .await;
    assert!(buy.ok);

    // Halt the account.
    let halt = handle
        .execute(
            "halt".into(),
            IpcCommand::RiskHalt {
                account_id: account.into(),
                mode: TradingMode::Paper,
                note: Some("test".into()),
            },
        )
        .await;
    assert!(halt.ok);

    // Close the 10-share position outside OM directly on the broker (now flat = 0).
    let _ = paper.place_order(&PlaceOrderRequest {
        internal_id: Uuid::now_v7(),
        client_tag: om_domain::ClientTag::parse("EXTCLOSE1").unwrap(),
        source: OrderSource::External,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Sell,
        product: Product::MIS,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity: 10,
        price: Some(Price::from_str_exact("1500.00").unwrap()),
        trigger_price: None,
        market_protection: None,
        confirm: true,
    });

    // Now make fetch_positions fail! Attempting to sell 10 while halted MUST fail closed!
    broker.fail_positions.store(true, Ordering::Relaxed);
    let sell = handle
        .execute(
            "sell".into(),
            IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                account_id: account.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Sell,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 10,
                price: Some(Price::from_str_exact("1500.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::ExitOrStop,
                request_id: Some("p02-sell".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("p02".into()),
            })),
        )
        .await;
    assert!(
        !sell.ok,
        "Failed position fetch while halted MUST refuse exit instead of opening a short: {sell:?}"
    );

    // Confirm broker position is still strictly 0 (never went to -10!).
    broker.fail_positions.store(false, Ordering::Relaxed);
    let pos = paper.fetch_positions(Utc::now()).unwrap();
    let net_qty: i64 = pos
        .positions
        .net
        .iter()
        .filter(|p| p.tradingsymbol == "INFY")
        .map(|p| p.quantity)
        .sum();
    assert_eq!(net_qty, 0, "position must remain flat (0), never -10");

    guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn home_lock_and_socket_bind_prevent_dual_daemons_and_protect_ordinary_files() {
    let dir = make_temp_dir("p03-lock");

    // 1. Exclusive home lock rejects second instance immediately.
    let lock1 = ExclusiveFileLock::acquire_om_home(&dir).expect("first home lock succeeds");
    assert!(
        ExclusiveFileLock::acquire_om_home(&dir).is_err(),
        "second home lock on same folder must fail"
    );
    drop(lock1);
    let _lock2 =
        ExclusiveFileLock::acquire_om_home(&dir).expect("lock released cleanly after drop");

    // 2. IpcServer::bind refuses to delete an ordinary file at OM_SOCKET.
    let ordinary_file = dir.join("not-a-socket.txt");
    std::fs::write(&ordinary_file, "important user data").unwrap();
    let hub = Arc::new(MarketHub::new(5, MarketCalendar::default(), None));
    let router = Arc::new(CoreRouter::new(hub, None));
    assert!(
        IpcServer::bind(&ordinary_file, Arc::clone(&router)).is_err(),
        "must refuse to bind over an ordinary file"
    );
    assert_eq!(
        std::fs::read_to_string(&ordinary_file).unwrap(),
        "important user data",
        "ordinary file must remain untouched"
    );

    // 3. Second IpcServer::bind on same live socket fails cleanly.
    let sock_path = dir.join("core.sock");
    let srv1 = IpcServer::bind(&sock_path, Arc::clone(&router)).expect("first socket bind");
    assert!(
        IpcServer::bind(&sock_path, Arc::clone(&router)).is_err(),
        "second socket bind on same path must fail while first server is alive"
    );
    drop(srv1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn broker_reduced_complete_order_never_inflates_filled_quantity() {
    let now = Utc::now();
    let mut order = Order::new_draft(
        "ACC-P04",
        TradingMode::Live,
        OrderSource::Ui,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        20,
        Some(Price::from_str_exact("1500.00").unwrap()),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
    order
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "B-REDUCED".into(),
                sub_status: Some("OPEN".into()),
            },
            now,
        )
        .unwrap();

    // Order for 20 was reduced to 5 in Kite web and completed with 5 filled!
    let snap = BrokerOrderSnapshot {
        broker_order_id: "B-REDUCED".into(),
        parent_order_id: None,
        tag: Some(order.client_tag.as_str().into()),
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::CNC,
        order_type: OrderType::Limit,
        quantity: 5,
        filled_quantity: 5,
        price: Some(Price::from_str_exact("1500.00").unwrap()),
        trigger_price: None,
        status: BrokerOrderStatus::Complete,
        status_message: None,
        order_timestamp_utc: now,
    };
    let outcome = apply_broker_snapshot_to_order(&mut order, &snap, now).unwrap();
    assert_eq!(outcome, TransitionOutcome::Transitioned);
    assert_eq!(
        order.filled_quantity, 5,
        "Filled_quantity must be exact 5, NEVER inflated to 20"
    );
    assert_eq!(order.state, OrderState::PartiallyCancelled);
    assert_eq!(order.remaining_quantity(), 0);

    // Malformed Complete with filled_quantity == 0 must raise AnomalyRequireHalt, not inflate!
    let mut order2 = Order::new_draft(
        "ACC-P04",
        TradingMode::Live,
        OrderSource::Ui,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        20,
        Some(Price::from_str_exact("1500.00").unwrap()),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    order2.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    order2
        .apply(OrderEvent::RiskPassedAndDequeued, now)
        .unwrap();
    order2
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "B-ZERO".into(),
                sub_status: None,
            },
            now,
        )
        .unwrap();
    let bad_snap = BrokerOrderSnapshot {
        broker_order_id: "B-ZERO".into(),
        filled_quantity: 0,
        ..snap
    };
    let bad_outcome = apply_broker_snapshot_to_order(&mut order2, &bad_snap, now).unwrap();
    assert!(matches!(
        bad_outcome,
        TransitionOutcome::AnomalyRequireHalt { .. }
    ));
}

#[tokio::test]
async fn paper_fills_reach_ledger_immediately_under_continuous_polling_and_daily_loss_halts() {
    let dir = make_temp_dir("p1-fills-loss");
    let account = "ACC-FILLS";
    let now = Utc::now();
    // 100,000 BOD capital -> 3% daily loss limit = 3,000.
    let ledger = open_seeded_ledger(&dir, account, "100000.00");
    let calendar = open_test_calendar(now);
    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    hub.load_instruments(vec![infy_inst()], Some(now.date_naive()));

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("100000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    let paper_tick = Arc::clone(&paper);
    let hub_tick = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |t| {
        if let Some(inst) = hub_tick.find_instrument_by_token(t.instrument_token) {
            let _ = paper_tick.on_market_tick(inst.exchange, &inst.tradingsymbol, t.clone());
        }
    }));

    hub.ingest_tick(make_tick(408065, "1500.00", Utc::now()), Instant::now());

    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            tick_interval_ms: 25,
            calendar,
            ..AccountActorConfig::paper_default(account, test_config())
        },
        ledger,
        Arc::clone(&paper) as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .expect("spawn actor");
    let handle = guard.handle();

    // Place resting Limit buy for 6 shares @ 1495.00 (notional 8,970 <= 10% BOD = 10,000).
    let resp = handle
        .execute(
            "resting".into(),
            IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                account_id: account.into(),
                mode: TradingMode::Paper,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 6,
                price: Some(Price::from_str_exact("1495.00").unwrap()),
                trigger_price: None,
                planned_stop_price: None,
                market_protection: None,
                role: OrderRole::Entry,
                request_id: Some("p1-resting".into()),
                confirm: true,
                confirm_warnings: true,
                override_note: Some("p1".into()),
            })),
        )
        .await;
    assert!(resp.ok, "resting buy failed: {resp:?}");
    let oid: Uuid = resp.data.as_ref().unwrap()["internal_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Now drop price to 1494.00 (triggers resting fill) while continuously polling every 15ms!
    hub.ingest_tick(make_tick(408065, "1494.00", Utc::now()), Instant::now());
    let mut filled_in_ledger = false;
    for _ in 0..20 {
        tokio::time::sleep(StdDuration::from_millis(15)).await;
        let show = handle
            .execute(
                "poll".into(),
                IpcCommand::OrderShow {
                    account_id: account.into(),
                    mode: TradingMode::Paper,
                    internal_id: oid,
                },
            )
            .await;
        if show.data.as_ref().unwrap()["order"]["state"] == "Filled"
            && show.data.as_ref().unwrap()["order"]["filled_quantity"] == 6
        {
            filled_in_ledger = true;
            break;
        }
    }
    assert!(
        filled_in_ledger,
        "Paper fill must reach SQLite immediately even under continuous 15ms command polling!"
    );

    // Autonomous daily loss auto-Halt (`RSK-4`, `STP-4`): drop INFY from 1494 to 900 -> 6 * 594 = 3,564 > 3,000 (3% BOD)!
    hub.ingest_tick(make_tick(408065, "900.00", Utc::now()), Instant::now());
    let mut auto_halted = false;
    for _ in 0..20 {
        tokio::time::sleep(StdDuration::from_millis(25)).await;
        let rs = handle
            .execute(
                "rs".into(),
                IpcCommand::RiskStatus {
                    account_id: account.into(),
                    mode: TradingMode::Paper,
                },
            )
            .await;
        if rs.data.as_ref().unwrap()["is_halted"] == true {
            let reason = rs.data.as_ref().unwrap()["halt_reason"]
                .as_str()
                .unwrap_or("");
            if reason.contains("AUTO_HALT_RSK4_DAILY_LOSS") {
                auto_halted = true;
                break;
            }
        }
    }
    assert!(
        auto_halted,
        "Daily loss breach (>3% BOD) must halt the account autonomously without order placement!"
    );

    guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn halt_is_immediate_despite_slow_broker_reads_and_failed_reconcile_never_strands_postbacks()
{
    let dir = make_temp_dir("p1-halt-reconcile");
    let account = "ACC-HALT";
    let now = Utc::now();
    let ledger = open_seeded_ledger(&dir, account, "1000000.00");
    let calendar = open_test_calendar(now);
    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    hub.load_instruments(vec![infy_inst()], Some(now.date_naive()));

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    hub.ingest_tick(make_tick(408065, "1500.00", Utc::now()), Instant::now());

    let broker = Arc::new(FaultableBroker::new(Arc::clone(&paper)));
    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            tick_interval_ms: 25,
            calendar,
            ..AccountActorConfig::paper_default(account, test_config())
        },
        ledger,
        Arc::clone(&broker) as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .expect("spawn actor");
    let handle = guard.handle();

    // 1. Slow broker reads (1,500ms each = 4.5s for 3 reads): Halt MUST complete in < 250ms!
    broker.delay_reads_ms.store(1_500, Ordering::Relaxed);
    let t0 = Instant::now();
    let halt_resp = handle
        .execute(
            "fast-halt".into(),
            IpcCommand::RiskHalt {
                account_id: account.into(),
                mode: TradingMode::Paper,
                note: Some("fast emergency".into()),
            },
        )
        .await;
    let halt_elapsed = t0.elapsed();
    assert!(halt_resp.ok);
    assert!(
        halt_elapsed < StdDuration::from_millis(250),
        "Halt took {halt_elapsed:?}; must NOT wait for broker reads!"
    );
    broker.delay_reads_ms.store(0, Ordering::Relaxed);

    // 2. Failed reconcile must NOT leave postback buffering stuck on, and must report error in Doctor!
    broker.fail_orders.store(true, Ordering::Relaxed);
    let rec_fail = handle
        .execute(
            "rec-fail".into(),
            IpcCommand::ReconcileNow {
                account_id: account.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert!(!rec_fail.ok);
    assert!(
        !hub.is_postback_buffering(),
        "Failed reconcile must disarm postback buffering so live updates are never stranded"
    );
    let doc = handle
        .execute(
            "doc".into(),
            IpcCommand::Doctor {
                account_id: account.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert!(
        doc.data.as_ref().unwrap()["last_reconcile_error"]
            .as_str()
            .is_some(),
        "Doctor must surface last_reconcile_error"
    );
    broker.fail_orders.store(false, Ordering::Relaxed);

    // 3. Reconnect epoch triggers immediate reconciliation even when flat!
    let _ = paper.place_order(&PlaceOrderRequest {
        internal_id: Uuid::now_v7(),
        client_tag: om_domain::ClientTag::parse("EXTRECONN1").unwrap(),
        source: OrderSource::External,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::CNC,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity: 3,
        price: Some(Price::from_str_exact("1400.00").unwrap()),
        trigger_price: None,
        market_protection: None,
        confirm: true,
    });
    hub.notify_ws_connected(Utc::now(), Instant::now());
    let mut imported = false;
    for _ in 0..20 {
        tokio::time::sleep(StdDuration::from_millis(25)).await;
        let list = handle
            .execute(
                "list".into(),
                IpcCommand::OrderList {
                    account_id: account.into(),
                    mode: TradingMode::Paper,
                    open_only: false,
                    limit: 20,
                },
            )
            .await;
        if list.data.as_ref().unwrap()["count"].as_u64().unwrap_or(0) >= 1 {
            imported = true;
            break;
        }
    }
    assert!(
        imported,
        "WS reconnect must trigger reconciliation even when no local orders are open!"
    );

    // 4. Unexplained broker position mismatch triggers STP-4 auto-Halt!
    let _ = handle
        .execute(
            "resume".into(),
            IpcCommand::RiskResume {
                account_id: account.into(),
                mode: TradingMode::Paper,
                confirm: true,
                note: "clear halt before mismatch drill".into(),
            },
        )
        .await;
    *broker.override_positions.lock().unwrap() = Some(vec![PositionEntry {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: 408065,
        product: Product::MIS,
        quantity: 25, // 25 intraday shares with ZERO matching trades/fills in ledger!
        overnight_quantity: 0,
        average_price: Price::from_str_exact("1500.00").unwrap(),
        last_price: Price::from_str_exact("1500.00").unwrap(),
        realised_pnl: Money::ZERO,
        unrealised_pnl: Money::ZERO,
        total_pnl: Money::ZERO,
    }]);
    let rec_mm = handle
        .execute(
            "rec-mm".into(),
            IpcCommand::ReconcileNow {
                account_id: account.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert!(rec_mm.ok);
    assert!(
        !rec_mm.data.as_ref().unwrap()["position_mismatches"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Reconcile must detect unexplained position mismatch"
    );
    let rs = handle
        .execute(
            "rs-mm".into(),
            IpcCommand::RiskStatus {
                account_id: account.into(),
                mode: TradingMode::Paper,
            },
        )
        .await;
    assert_eq!(rs.data.as_ref().unwrap()["is_halted"], true);
    assert!(rs.data.as_ref().unwrap()["halt_reason"]
        .as_str()
        .unwrap_or("")
        .contains("AUTO_HALT_POSITION_MISMATCH"));

    // Pure helper unit check too.
    let mismatches = detect_position_mismatches(
        &HashMap::new(),
        &[PositionEntry {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            instrument_token: 408065,
            product: Product::MIS,
            quantity: 5,
            overnight_quantity: 0,
            average_price: Price::from_str_exact("1500.00").unwrap(),
            last_price: Price::from_str_exact("1500.00").unwrap(),
            realised_pnl: Money::ZERO,
            unrealised_pnl: Money::ZERO,
            total_pnl: Money::ZERO,
        }],
    );
    assert_eq!(mismatches.len(), 1);

    guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn same_second_ticks_candles_0600_ledger_bounded_line_ws_backoff_and_mcx_multiplier() {
    // 1. MCX/CDS explicit multiplier (NOT lot_size = 1).
    assert_eq!(
        default_contract_multiplier(Exchange::MCX, "CRUDEOIL"),
        Some(Decimal::from(100))
    );
    assert_eq!(
        default_contract_multiplier(Exchange::CDS, "USDINR"),
        Some(Decimal::from(1_000))
    );

    // 2. Three ticks in the EXACT SAME exchange second -> all 3 stored with sequence 0, 1, 2!
    let mem = Arc::new(InMemoryMarketHistoryStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(
        Arc::clone(&mem) as Arc<dyn MarketHistoryStore>,
        64,
    ));
    let hub = MarketHub::new(5, MarketCalendar::default(), Some(Arc::clone(&sink)));
    hub.load_instruments(vec![infy_inst()], Some(Utc::now().date_naive()));

    let t0 = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 10).unwrap();
    let mono = Instant::now();
    hub.ingest_tick(make_tick(408065, "1500.00", t0), mono);
    hub.ingest_tick(make_tick(408065, "1501.00", t0), mono);
    hub.ingest_tick(make_tick(408065, "1502.00", t0), mono);
    // Advance into minute 04:31 so minute 04:30 candle closes & emits!
    let t1 = Utc.with_ymd_and_hms(2026, 7, 15, 4, 31, 1).unwrap();
    hub.ingest_tick(make_tick(408065, "1503.00", t1), mono);
    sink.flush_blocking().expect("flush");

    let ticks = sink
        .query_ticks(&TickQuery {
            instrument_token: 408065,
            range: TimeRange::new(t0 - Duration::seconds(1), t1 + Duration::seconds(1)).unwrap(),
            limit: None,
        })
        .unwrap();
    assert_eq!(
        ticks.len(),
        4,
        "All 3 same-second ticks + next-minute tick must be stored without loss"
    );
    assert_eq!(
        ticks.iter().take(3).map(|t| t.sequence).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );

    let candles = sink
        .query_candles(&CandleQuery {
            instrument_token: 408065,
            interval: CandleInterval::Minute1,
            range: TimeRange::new(t0 - Duration::minutes(1), t1 + Duration::minutes(1)).unwrap(),
            include_incomplete: true,
            limit: None,
        })
        .unwrap();
    assert_eq!(candles.len(), 1, "Finalized 1m candle must be persisted");
    // The feed started at :10, so this bar lacks its first ten seconds and must not
    // be reported as complete.
    assert!(!candles[0].is_complete);
    assert_eq!(candles[0].open, Price::from_str_exact("1500.00").unwrap());
    assert_eq!(candles[0].high, Price::from_str_exact("1502.00").unwrap());
    assert_eq!(candles[0].close, Price::from_str_exact("1502.00").unwrap());

    // 3. Ledger DB & audit anchor created as 0600.
    let dir = make_temp_dir("p2-perms");
    let mut ledger = open_seeded_ledger(&dir, "ACC-PERM", "100000.00");
    let db_mode = std::fs::metadata(dir.join("ledger.db"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let anchor_mode = std::fs::metadata(dir.join("audit.anchor"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(db_mode, 0o600, "ledger.db must be 0600");
    assert_eq!(anchor_mode, 0o600, "audit.anchor must be 0600");
    // O(1) audit head check passes when intact.
    assert!(ledger.verify_audit_head_fast().is_ok());
    let _ = std::fs::remove_dir_all(&dir);

    // 4. Bounded line read refuses > max_bytes BEFORE buffering gigabytes.
    let huge = vec![b'a'; 2048];
    let mut cursor = tokio::io::BufReader::new(std::io::Cursor::new(huge));
    let err = read_bounded_line(&mut cursor, 512).await.unwrap_err();
    assert!(matches!(err, BoundedLineError::TooLarge { max_bytes: 512 }));

    // 5. WS backoff doubles on short drops and resets only after stable >= 10s.
    let max_b = StdDuration::from_secs(30);
    let stable = StdDuration::from_secs(10);
    let b1 = next_ws_backoff(
        StdDuration::from_secs(1),
        StdDuration::from_millis(50),
        stable,
        max_b,
    );
    assert_eq!(b1, StdDuration::from_secs(2));
    let b2 = next_ws_backoff(b1, StdDuration::from_secs(1), stable, max_b);
    assert_eq!(b2, StdDuration::from_secs(4));
    let b_reset = next_ws_backoff(b2, StdDuration::from_secs(15), stable, max_b);
    assert_eq!(b_reset, StdDuration::from_secs(1));
}
