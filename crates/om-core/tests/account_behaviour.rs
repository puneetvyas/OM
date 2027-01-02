//! What an account does with positions, orders, Halt, Flatten and market data.

#[path = "account_behaviour/identity.rs"]
mod identity;
#[path = "account_behaviour/modify_news.rs"]
mod modify_news;
#[path = "account_behaviour/off_thread.rs"]
mod off_thread;
#[path = "account_behaviour/order_terms.rs"]
mod order_terms;
#[path = "account_behaviour/prior_day.rs"]
mod prior_day;
#[path = "account_behaviour/replies.rs"]
mod replies;
#[path = "account_behaviour/settle_modify.rs"]
mod settle_modify;
mod support;

use chrono::{DateTime, Duration, TimeZone, Utc};
use futures_util::{SinkExt, StreamExt};
use om_broker::{BrokerAdapter, HoldingSnapshot, MarketCalendar, PlaceOrderRequest};
use om_core::{KiteWsDriver, MarketHub, OffPathHistorySink};
use om_domain::{
    ClientTag, Exchange, Money, Order, OrderEvent, OrderRole, OrderSource, OrderState, OrderType,
    Product, Side, Validity,
};
use om_ipc::IpcCommand;
use om_market_history::{
    CandleInterval, CandleQuery, CandleRecord, InMemoryMarketHistoryStore, TickQuery, TimeRange,
};
use om_storage::{FillRecord, Ledger};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use support::{instrument, ledger, place, price, tick, Rig, ACCOUNT, INFY, PAPER};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

// --- Position check ---

/// Records a filled buy of 10 INFY at `filled_utc`.
fn record_buy(ledger: &mut Ledger, filled_utc: DateTime<Utc>) {
    let mut order = Order::new_draft(
        ACCOUNT,
        PAPER,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        INFY,
        Side::Buy,
        Product::NRML,
        OrderType::Limit,
        Validity::Day,
        10,
        Some(price("1500.00")),
        None,
        None,
        None,
        None,
        filled_utc,
    )
    .unwrap();
    let mut from = None;
    for event in [
        None,
        Some(OrderEvent::BeginRiskCheck),
        Some(OrderEvent::RiskPassedAndDequeued),
        Some(OrderEvent::BrokerAcknowledged {
            broker_order_id: "OLD-1".into(),
            sub_status: None,
        }),
    ] {
        if let Some(event) = event {
            order.apply(event, filled_utc).unwrap();
        }
        ledger
            .save_order_transition(&mut order, from, "test", "{}", filled_utc)
            .unwrap();
        from = Some(order.state);
    }
    order
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "OLD-1".into(),
                cumulative_filled: 10,
            },
            filled_utc,
        )
        .unwrap();
    let internal_id = order.internal_id;
    ledger
        .record_fill_and_order_transition(
            &mut order,
            OrderState::Acknowledged,
            "test",
            "{}",
            &FillRecord {
                fill_id: Uuid::now_v7(),
                internal_id,
                broker_order_id: "OLD-1".into(),
                broker_trade_id: "T-1".into(),
                qty: 10,
                price: price("1500.00"),
                est_charges: Money::ZERO,
                actual_charges: None,
                filled_utc,
            },
            filled_utc,
        )
        .unwrap();
}

#[tokio::test]
async fn a_position_held_overnight_is_not_a_mismatch() {
    let mut ledger = ledger();
    record_buy(&mut ledger, Utc::now() - Duration::days(2));
    let rig = Rig::start_with(ledger, |broker| {
        *broker.positions.lock().unwrap() = Some(vec![om_broker::PositionEntry {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            instrument_token: INFY,
            product: Product::NRML,
            quantity: 10,
            overnight_quantity: 10,
            average_price: price("1500.00"),
            last_price: price("1500.00"),
            realised_pnl: Money::ZERO,
            unrealised_pnl: Money::ZERO,
            total_pnl: Money::ZERO,
        }]);
    });
    let report = rig.reconcile().await;
    assert_eq!(report["position_mismatches"], serde_json::json!([]));
    assert_eq!(rig.risk_status().await["is_halted"], false);
}

#[tokio::test]
async fn selling_from_holdings_is_not_a_mismatch() {
    let rig = Rig::start_with(ledger(), |broker| {
        broker.paper.seed_holding(HoldingSnapshot {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            instrument_token: INFY,
            isin: "INE009A01021".into(),
            quantity: 10,
            t1_quantity: 0,
            pledged_quantity: 0,
            average_price: price("1400.00"),
            last_price: price("1500.00"),
            pnl: Money::ZERO,
        });
    });
    let sale = rig
        .place(|p| {
            p.side = Side::Sell;
            p.product = Product::CNC;
            p.role = OrderRole::ExitOrStop;
        })
        .await;
    assert!(sale.ok, "{sale:?}");
    let report = rig.reconcile().await;
    assert_eq!(report["position_mismatches"], serde_json::json!([]));
    assert_eq!(rig.risk_status().await["is_halted"], false);
}

/// Buys 10 INFY at the broker without OM knowing.
fn trade_outside_om(rig: &Rig, tag: &str) {
    rig.broker
        .paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::parse(tag).unwrap(),
            source: OrderSource::External,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            validity: Validity::Day,
            quantity: 10,
            price: Some(price("1500.00")),
            trigger_price: None,
            market_protection: None,
            confirm: true,
        })
        .unwrap();
}

#[tokio::test]
async fn a_trade_that_lands_between_two_broker_reads_does_not_halt() {
    let rig = Rig::start();
    trade_outside_om(&rig, "EXTERNAL1");
    // The first order and trade reads miss it; the position read already shows it.
    rig.broker.lagging_reads.store(2, Ordering::Relaxed);
    let report = rig.reconcile().await;
    assert_eq!(report["position_mismatches"], serde_json::json!([]));
    assert_eq!(report["fills_recorded"], 1);
    assert_eq!(rig.risk_status().await["is_halted"], false);
}

#[tokio::test]
async fn resume_accepts_a_known_difference_but_not_a_new_one() {
    let rig = Rig::start();
    trade_outside_om(&rig, "EXTERNAL1");
    rig.broker.lagging_reads.store(u64::MAX, Ordering::Relaxed);
    rig.reconcile().await;
    assert_eq!(rig.risk_status().await["is_halted"], true);

    assert!(rig.resume().await.ok);
    rig.reconcile().await;
    assert_eq!(rig.risk_status().await["is_halted"], false);

    trade_outside_om(&rig, "EXTERNAL2");
    rig.reconcile().await;
    assert_eq!(rig.risk_status().await["is_halted"], true);
}

// --- Flatten ---

#[tokio::test]
async fn a_blocked_flatten_close_is_not_retried_as_new_orders() {
    let rig = Rig::start();
    assert!(rig.place(|_| {}).await.ok);
    // Let the price go stale, so a market close is refused.
    tokio::time::sleep(StdDuration::from_millis(5_500)).await;
    let orders = rig.order_count().await;
    let reads = rig.broker.reads.load(Ordering::Relaxed);
    let flatten = rig
        .send(IpcCommand::RiskFlatten {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            confirm: true,
            note: None,
            symbols: None,
            bounded_limit_prices: None,
        })
        .await;
    assert!(flatten.ok, "{flatten:?}");
    tokio::time::sleep(StdDuration::from_secs(3)).await;

    assert!(rig.order_count().await <= orders + 1);
    let reads = rig.broker.reads.load(Ordering::Relaxed) - reads;
    assert!(reads <= 10, "{reads} broker reads in 3 s");

    // It still closes by itself once prices return.
    rig.quote("1500.00");
    tokio::time::sleep(StdDuration::from_millis(1_500)).await;
    let status = rig.risk_status().await;
    assert_eq!(status["active_flatten_sessions"], serde_json::json!([]));
}

// --- Halt ---

#[tokio::test]
async fn halt_keeps_a_protective_stop_after_a_failed_position_read() {
    let rig = Rig::start();
    assert!(rig.place(|_| {}).await.ok);
    let stop = rig
        .place(|p| {
            p.side = Side::Sell;
            p.order_type = OrderType::StopLossLimit;
            p.price = Some(price("1470.00"));
            p.trigger_price = Some(price("1475.00"));
            p.role = OrderRole::ExitOrStop;
        })
        .await;
    let stop_id = stop.data.expect("stop placed")["internal_id"].clone();

    rig.broker.fail_positions.store(true, Ordering::Relaxed);
    let positions = rig
        .send(IpcCommand::Positions {
            account_id: ACCOUNT.into(),
            mode: PAPER,
        })
        .await;
    assert!(!positions.ok);
    let halt = rig.halt().await.data.unwrap();
    assert_eq!(
        halt["preserved_protective_stop_ids"],
        serde_json::json!([stop_id])
    );
}

#[tokio::test]
async fn halt_overtakes_an_order_that_is_still_reading_the_broker() {
    let rig = Arc::new(Rig::start());
    rig.broker.read_delay_ms.store(700, Ordering::Relaxed);
    let ordering = Arc::clone(&rig);
    let order = tokio::spawn(async move { ordering.place(|_| {}).await });
    tokio::time::sleep(StdDuration::from_millis(200)).await;

    let asked = Instant::now();
    assert!(rig.halt().await.ok);
    // At most the read already in progress.
    assert!(
        asked.elapsed() < StdDuration::from_millis(900),
        "{:?}",
        asked.elapsed()
    );
    let order = order.await.unwrap();
    assert_eq!(order.exit_code, 3);
    assert_eq!(order.error.unwrap().code, "HALT_REQUESTED");
    assert!(rig.broker.paper.fetch_orders().unwrap().items.is_empty());
}

#[tokio::test]
async fn an_order_that_waited_too_long_is_not_sent() {
    let rig = Arc::new(Rig::start());
    rig.broker.read_delay_ms.store(1_800, Ordering::Relaxed);
    let first = Arc::clone(&rig);
    let first = tokio::spawn(async move { first.place(|_| {}).await });
    tokio::time::sleep(StdDuration::from_millis(50)).await;
    let late = rig.place(|p| p.quantity = 7).await;
    assert_eq!(late.error.unwrap().code, "COMMAND_EXPIRED");
    first.await.unwrap();
    let sent = rig.broker.paper.fetch_orders().unwrap().items;
    assert!(sent.iter().all(|o| o.quantity != 7));
}

// --- Reconciliation retries ---

#[tokio::test]
async fn a_failed_reconciliation_after_a_reconnect_backs_off() {
    let rig = Rig::start();
    rig.broker.fail_orders.store(true, Ordering::Relaxed);
    let before = rig.broker.reads.load(Ordering::Relaxed);
    rig.hub.notify_ws_connected(Utc::now(), Instant::now());
    tokio::time::sleep(StdDuration::from_millis(3_500)).await;
    let attempts = rig.broker.reads.load(Ordering::Relaxed) - before;
    // At once, after 1 s and after 2 s more.
    assert!((2..=3).contains(&attempts), "{attempts} attempts");
}

// --- Repeated request IDs and drafts ---

#[tokio::test]
async fn a_repeated_request_reports_what_became_of_the_first() {
    let rig = Rig::start();
    let draft = |p: &mut om_ipc::PlaceOrderParams| {
        p.request_id = Some("same".into());
        p.price = Some(price("1600.00"));
        p.confirm_warnings = false;
        p.override_note = None;
    };
    let first = rig.place(draft).await;
    assert_eq!(first.error.unwrap().code, "RISK_WARN_CONFIRM_REQUIRED");
    let again = rig.place(draft).await;
    assert_eq!(again.exit_code, 3, "a draft was never sent: {again:?}");

    let other = rig
        .place(|p| {
            draft(p);
            p.quantity = 9;
        })
        .await;
    assert_eq!(other.exit_code, 2);
    assert_eq!(other.error.unwrap().code, "REQUEST_ID_REUSED");

    let sent = |p: &mut om_ipc::PlaceOrderParams| p.request_id = Some("sent".into());
    let first = rig.place(sent).await.data.unwrap();
    let again = rig.place(sent).await.data.expect("accepted by the broker");
    assert_eq!(again["idempotent_replay"], true);
    assert_eq!(again["internal_id"], first["internal_id"]);
}

#[tokio::test]
async fn confirming_a_draft_does_not_accept_warnings_nobody_has_seen() {
    let rig = Rig::start();
    let draft = rig
        .place(|p| {
            p.price = Some(price("1600.00"));
            p.confirm_warnings = false;
            p.override_note = None;
        })
        .await;
    let id: Uuid =
        serde_json::from_value(draft.error.unwrap().detail.unwrap()["draft_internal_id"].clone())
            .unwrap();
    // The same trade placed meanwhile makes the draft a duplicate.
    assert!(rig.place(|_| {}).await.ok);

    let confirm = |confirm| IpcCommand::OrderConfirmDraft {
        account_id: ACCOUNT.into(),
        mode: PAPER,
        internal_id: id,
        confirm,
        override_note: Some("fine".into()),
    };
    let preview = rig.send(confirm(false)).await.data.unwrap();
    assert_eq!(preview["new_warnings"], serde_json::json!(["RSK-7"]));
    let refused = rig.send(confirm(true)).await;
    assert_eq!(refused.error.unwrap().code, "RISK_WARN_CONFIRM_REQUIRED");
    let accepted = rig.send(confirm(true)).await;
    assert!(accepted.ok, "{accepted:?}");
}

// --- Honest refusals ---

#[tokio::test]
async fn contracts_om_cannot_value_are_refused() {
    let rig = Rig::start();
    let unknown = rig.place(|p| p.tradingsymbol = "NOSUCH".into()).await;
    assert_eq!(unknown.error.unwrap().code, "UNKNOWN_INSTRUMENT");
    let unsized_contract = rig
        .place(|p| {
            p.exchange = Exchange::MCX;
            p.tradingsymbol = "COTTON27JANFUT".into();
            p.product = Product::NRML;
        })
        .await;
    assert_eq!(unsized_contract.exit_code, 3);
    assert_eq!(
        unsized_contract.error.unwrap().code,
        "CONTRACT_SIZE_UNKNOWN"
    );
}

#[tokio::test]
async fn logout_does_not_claim_to_have_worked() {
    let reply = Rig::start()
        .send(IpcCommand::SessionLogout {
            account_id: ACCOUNT.into(),
            mode: PAPER,
        })
        .await;
    assert_eq!(reply.error.unwrap().code, "LOGOUT_NOT_AVAILABLE");
}

// --- Market data ---

/// Fails instead of hanging where the system blocks or stalls a local connection.
#[track_caller]
fn soon<F: std::future::Future>(step: F) -> impl std::future::Future<Output = F::Output> {
    let line = std::panic::Location::caller().line();
    async move {
        tokio::time::timeout(StdDuration::from_secs(5), step)
            .await
            .unwrap_or_else(|_| panic!("nothing happened within 5 s at line {line}"))
    }
}

#[tokio::test]
async fn the_feed_subscribes_to_what_is_traded_and_reports_every_connection() {
    let rig = Rig::start();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (stop, stopped) = watch::channel(false);
    let driver = tokio::spawn(KiteWsDriver::new(url, Arc::clone(&rig.hub)).run(stopped));
    let (socket, _) = soon(listener.accept()).await.unwrap();
    let mut kite = soon(tokio_tungstenite::accept_async(socket)).await.unwrap();

    assert!(rig.place(|_| {}).await.ok);
    let request = soon(kite.next()).await.unwrap().unwrap();
    let request: serde_json::Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
    assert_eq!(
        request,
        serde_json::json!({ "a": "subscribe", "v": [INFY] })
    );
    assert_eq!(rig.hub.connection_epoch(), 1, "first connection counts");

    kite.send(Message::Close(None)).await.unwrap();
    drop(kite);
    let (socket, _) = soon(listener.accept()).await.unwrap();
    let mut kite = soon(tokio_tungstenite::accept_async(socket)).await.unwrap();
    let request = soon(kite.next()).await.unwrap().unwrap();
    assert!(request.to_text().unwrap().contains("subscribe"));
    assert_eq!(rig.hub.connection_epoch(), 2);

    stop.send(true).unwrap();
    soon(driver).await.unwrap();
}

#[test]
fn raising_a_priority_never_drops_a_subscription() {
    let hub = MarketHub::new(5, MarketCalendar::default(), None);
    hub.load_instruments(vec![instrument(Exchange::NSE, "INFY", INFY)], None);
    let wanted = hub.watch_subscriptions();
    use om_broker::SubscriptionPriority::{OpenPositionOrOrder, Watchlist};
    for priority in [Watchlist, OpenPositionOrOrder, Watchlist] {
        hub.subscribe(Exchange::NSE, "infy", priority);
        assert_eq!(**wanted.borrow(), BTreeSet::from([INFY]));
    }
    hub.subscribe(Exchange::NSE, "NOSUCH", Watchlist);
    assert_eq!(hub.unsubscribed_over_limit(), 0);
}

struct History {
    hub: MarketHub,
    sink: Arc<OffPathHistorySink>,
}

impl History {
    fn new() -> Self {
        let store = Arc::new(InMemoryMarketHistoryStore::new());
        let sink = Arc::new(OffPathHistorySink::spawn(store, 256));
        let hub = MarketHub::new(5, MarketCalendar::default(), Some(Arc::clone(&sink)));
        hub.load_instruments(vec![instrument(Exchange::NSE, "INFY", INFY)], None);
        Self { hub, sink }
    }

    fn tick(&self, second: i64, last_price: &str, day_volume: u64) {
        let mut tick = tick(INFY, last_price, Self::at(second));
        tick.volume_traded = Some(day_volume);
        tick.last_traded_qty = Some(1);
        self.hub.ingest_tick(tick, Instant::now());
    }

    fn at(second: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap() + Duration::seconds(second)
    }

    fn range() -> TimeRange {
        TimeRange::new(Self::at(-60), Self::at(600)).unwrap()
    }

    fn candles(&self) -> Vec<CandleRecord> {
        self.sink.flush_blocking().unwrap();
        self.sink
            .query_candles(&CandleQuery {
                instrument_token: INFY,
                interval: CandleInterval::Minute1,
                range: Self::range(),
                include_incomplete: true,
                limit: None,
            })
            .unwrap()
    }

    fn tick_count(&self) -> usize {
        self.sink.flush_blocking().unwrap();
        self.sink
            .query_ticks(&TickQuery {
                instrument_token: INFY,
                range: Self::range(),
                limit: None,
            })
            .unwrap()
            .len()
    }
}

#[test]
fn candles_count_traded_volume_and_admit_gaps() {
    let history = History::new();
    history.tick(10, "1500.00", 1_000);
    history.tick(61, "1501.00", 1_400);
    history.tick(90, "1502.00", 1_900);
    history.tick(125, "1503.00", 2_000);
    // Nothing more trades, and the last bar must still be stored.
    history.hub.store_finished_candles(History::at(186));

    let bars = history.candles();
    let shape: Vec<_> = bars.iter().map(|b| (b.volume, b.is_complete)).collect();
    // Volume comes from the exchange's running total, not from the last trade's size. The first
    // bar started late, so it is incomplete.
    assert_eq!(shape, [(0, false), (900, true), (100, true)]);

    history.tick(200, "1504.00", 2_100);
    history
        .hub
        .notify_ws_connected(History::at(210), Instant::now());
    history.tick(215, "1505.00", 2_900);
    history.hub.store_all_candles(History::at(220));
    assert!(!history.candles()[3].is_complete, "the feed dropped");
}

#[test]
fn ticks_are_never_lost_or_invented_in_history() {
    let history = History::new();
    // Exchange time goes back and forth between two seconds.
    for second in [10, 11, 10, 11] {
        history.tick(second, "1500.00", 1_000);
    }
    assert_eq!(history.tick_count(), 4);

    history
        .hub
        .ingest_simulated_tick(tick(INFY, "1.00", History::at(20)), Instant::now());
    assert_eq!(history.tick_count(), 4, "simulated prices are not history");
}

// --- Lost answers ---

#[test]
fn every_command_that_can_change_orders_is_known_as_one() {
    assert!(place(|_| {}).may_change_orders());
    assert!(!place(|p| p.confirm = false).may_change_orders());
    let (account_id, mode) = (ACCOUNT.to_string(), PAPER);
    assert!(IpcCommand::RiskHalt {
        account_id: account_id.clone(),
        mode,
        note: None,
    }
    .may_change_orders());
    assert!(IpcCommand::OrderCancel {
        account_id: account_id.clone(),
        mode,
        internal_id: Uuid::nil(),
        reason: String::new(),
        confirm: true,
    }
    .may_change_orders());
    assert!(!IpcCommand::Positions { account_id, mode }.may_change_orders());
}
