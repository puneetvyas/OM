//! A running account with a Paper broker whose faults and delays the test controls.

use chrono::{DateTime, NaiveTime, Utc};
use om_broker::{
    ist_offset, BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerExecutionUpdate,
    BrokerTradeSnapshot, CancelOrderRequest, FetchBatch, HoldingSnapshot, MarginQuery,
    MarginsSnapshot, MarketCalendar, MarketTick, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionEntry, PositionsFetchResult, SessionInfo, TickMode,
};
use om_core::{
    spawn_account_actor, AccountActorConfig, AccountActorGuard, AccountActorHandle, MarketHub,
};
use om_domain::{
    BrokerOrderSnapshot, Exchange, Instrument, Money, OmConfig, OrderRole, OrderType, Price,
    Product, Side, TradingMode, Validity,
};
use om_ipc::{IpcCommand, IpcResponse, PlaceOrderParams};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, InMemoryAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ACCOUNT: &str = "ACC-R2";
pub const INFY: u64 = 408065;
pub const PAPER: TradingMode = TradingMode::Paper;

pub fn price(raw: &str) -> Price {
    Price::from_str_exact(raw).unwrap()
}

pub fn instrument(exchange: Exchange, symbol: &str, token: u64) -> Instrument {
    Instrument {
        instrument_token: token,
        exchange,
        tradingsymbol: symbol.into(),
        name: Some(symbol.into()),
        instrument_type: if exchange == Exchange::NSE {
            "EQ"
        } else {
            "FUT"
        }
        .into(),
        segment: format!("{exchange:?}"),
        expiry: None,
        strike: None,
        lot_size: 1,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    }
}

pub fn tick(token: u64, last_price: &str, at_utc: DateTime<Utc>) -> MarketTick {
    MarketTick {
        instrument_token: token,
        mode: TickMode::Ltp,
        tradable: true,
        last_price: price(last_price),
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
        exchange_timestamp_utc: Some(at_utc),
        depth_buy: Vec::new(),
        depth_sell: Vec::new(),
        received_utc: at_utc,
    }
}

pub fn ledger() -> Ledger {
    let mut ledger = Ledger::open_in_memory(
        SecretString::new("r2-test-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: ACCOUNT.into(),
            label: "Test account".into(),
            color_hex: "#2563EB".into(),
            mode_default: PAPER,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: Utc::now(),
        })
        .unwrap();
    ledger
}

type Action = Box<dyn FnOnce() + Send>;

pub struct FaultyBroker {
    pub paper: PaperBrokerAdapter,
    pub fail_positions: AtomicBool,
    pub fail_margins: AtomicBool,
    pub fail_orders: AtomicBool,
    pub read_delay_ms: AtomicU64,
    pub reads: AtomicU64,
    /// This many order and trade reads still return nothing, as if the broker lagged.
    pub lagging_reads: AtomicU64,
    pub positions: Mutex<Option<Vec<PositionEntry>>>,
    /// Every placement is refused at once, without a broker order ID.
    pub reject_places: AtomicBool,
    /// This many placements still reach the broker 30 ms after OM sends them.
    pub slow_places: AtomicU64,
    /// Recorded `(instant, client_tag, side)` for every `place_order` call reaching the broker.
    pub place_log: Mutex<Vec<(Instant, String, Side)>>,
    /// Extra unsupported order rows injected into `fetch_orders` for fail-closed tests.
    pub extra_unsupported_orders: Mutex<Vec<om_broker::UnsupportedBrokerRow>>,
    /// Extra orders `fetch_orders` lists, as if the broker still held them.
    pub extra_orders: Mutex<Vec<BrokerOrderSnapshot>>,
    /// Extra trades `fetch_trades` lists.
    pub extra_trades: Mutex<Vec<BrokerTradeSnapshot>>,
    /// Extra trade rows that OM cannot represent.
    pub extra_unsupported_trades: Mutex<Vec<om_broker::UnsupportedBrokerRow>>,
    /// Extra position rows that OM cannot represent.
    pub extra_unsupported_positions: Mutex<Vec<om_broker::UnsupportedBrokerRow>>,
    /// Happens once, just after the broker has answered the next position read.
    pub after_position_read: Mutex<Option<Action>>,
    /// Happens once, while the broker works on the next margin estimate.
    pub during_margin_estimate: Mutex<Option<Action>>,
    pub margin_estimates: AtomicU64,
}

impl FaultyBroker {
    fn before_read(&self) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(
            self.read_delay_ms.load(Ordering::Relaxed),
        ));
    }

    fn lags(&self) -> bool {
        take_one(&self.lagging_reads)
    }
}

/// Uses up one of `left`, if any remain.
fn take_one(left: &AtomicU64) -> bool {
    let n = left.load(Ordering::Relaxed);
    left.store(n.saturating_sub(1), Ordering::Relaxed);
    n > 0
}

fn empty<T>() -> FetchBatch<T> {
    FetchBatch {
        items: Vec::new(),
        unsupported: Vec::new(),
    }
}

fn down() -> BrokerError {
    BrokerError::Connectivity("simulated outage".into())
}

impl BrokerAdapter for FaultyBroker {
    fn kind(&self) -> BrokerAdapterKind {
        self.paper.kind()
    }
    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        self.paper.session_info(now_utc)
    }
    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        if self.reject_places.load(Ordering::Relaxed) {
            return Err(BrokerError::Rejected {
                plain_reason: "Not allowed".into(),
                raw_reason: "simulated".into(),
            });
        }
        if take_one(&self.slow_places) {
            std::thread::sleep(Duration::from_millis(30));
        }
        self.place_log.lock().unwrap().push((
            Instant::now(),
            req.client_tag.as_str().to_string(),
            req.side,
        ));
        self.paper.place_order(req)
    }
    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.paper.modify_order(req)
    }
    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.paper.cancel_order(req)
    }
    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        self.before_read();
        if self.fail_orders.load(Ordering::Relaxed) {
            return Err(down());
        }
        let mut batch = if self.lags() {
            empty()
        } else {
            self.paper.fetch_orders()?
        };
        batch
            .items
            .extend(self.extra_orders.lock().unwrap().clone());
        batch
            .unsupported
            .extend(self.extra_unsupported_orders.lock().unwrap().clone());
        Ok(batch)
    }
    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        self.before_read();
        if self.lags() {
            return Ok(empty());
        }
        let mut batch = self.paper.fetch_trades()?;
        batch
            .items
            .extend(self.extra_trades.lock().unwrap().clone());
        batch
            .unsupported
            .extend(self.extra_unsupported_trades.lock().unwrap().clone());
        Ok(batch)
    }
    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        self.before_read();
        if self.fail_positions.load(Ordering::Relaxed) {
            return Err(down());
        }
        let mut read = self.paper.fetch_positions(now_utc)?;
        if let Some(net) = self.positions.lock().unwrap().clone() {
            read.positions.net = net;
        }
        read.unsupported
            .extend(self.extra_unsupported_positions.lock().unwrap().clone());
        if let Some(action) = self.after_position_read.lock().unwrap().take() {
            action();
        }
        Ok(read)
    }
    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        self.before_read();
        self.paper.fetch_holdings()
    }
    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        self.before_read();
        if self.fail_margins.load(Ordering::Relaxed) {
            return Err(down());
        }
        self.paper.fetch_margins(now_utc)
    }
    fn drain_execution_updates(&self) -> Vec<BrokerExecutionUpdate> {
        self.paper.drain_execution_updates()
    }
    fn estimate_margin(&self, query: &MarginQuery<'_>) -> Option<Money> {
        self.margin_estimates.fetch_add(1, Ordering::Relaxed);
        if let Some(action) = self.during_margin_estimate.lock().unwrap().take() {
            action();
        }
        self.paper.estimate_margin(query)
    }
}

pub struct Rig {
    pub account: AccountActorHandle,
    pub broker: Arc<FaultyBroker>,
    pub hub: Arc<MarketHub>,
    _guard: AccountActorGuard,
}

/// Calendar with NSE and MCX open all day today and tomorrow IST so tests pass after 15:30 IST
/// and on weekends/holidays.
pub fn open_test_calendar(now_utc: DateTime<Utc>) -> MarketCalendar {
    let mut cal = MarketCalendar::default();
    let today = now_utc.with_timezone(&ist_offset()).date_naive();
    let last = NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
    for date in today.iter_days().take(2) {
        for exchange in [Exchange::NSE, Exchange::MCX] {
            cal.holidays.remove(&(exchange, date));
            cal.add_special_session(exchange, date, NaiveTime::MIN, last);
        }
    }
    cal
}

impl Rig {
    pub fn start() -> Self {
        Self::start_with(ledger(), |_| {})
    }

    pub fn start_with(ledger: Ledger, prepare: impl FnOnce(&FaultyBroker)) -> Self {
        Self::start_configured(ledger, |_| {}, prepare)
    }

    pub fn start_configured(
        ledger: Ledger,
        configure: impl FnOnce(&mut OmConfig),
        prepare: impl FnOnce(&FaultyBroker),
    ) -> Self {
        Self::start_with_actor_cfg(ledger, configure, |_| {}, prepare)
    }

    pub fn start_with_actor_cfg(
        ledger: Ledger,
        configure: impl FnOnce(&mut OmConfig),
        configure_actor: impl FnOnce(&mut AccountActorConfig),
        prepare: impl FnOnce(&FaultyBroker),
    ) -> Self {
        let now = Utc::now();
        let calendar = open_test_calendar(now);
        let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
        hub.load_instruments(
            vec![
                instrument(Exchange::NSE, "INFY", INFY),
                instrument(Exchange::MCX, "COTTON27JANFUT", 777),
            ],
            Some(now.date_naive()),
        );
        let paper = PaperBrokerAdapter::with_calendar(
            PaperEngineConfig::with_capital(ACCOUNT, Money::from_str_exact("1000000.00").unwrap()),
            calendar.clone(),
            now,
        );
        paper.register_instrument(Exchange::NSE, "INFY", INFY, false, Decimal::new(5, 2));
        let broker = Arc::new(FaultyBroker {
            paper,
            fail_positions: AtomicBool::new(false),
            fail_margins: AtomicBool::new(false),
            fail_orders: AtomicBool::new(false),
            read_delay_ms: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            lagging_reads: AtomicU64::new(0),
            positions: Mutex::new(None),
            reject_places: AtomicBool::new(false),
            slow_places: AtomicU64::new(0),
            place_log: Mutex::new(Vec::new()),
            extra_unsupported_orders: Mutex::new(Vec::new()),
            extra_orders: Mutex::new(Vec::new()),
            extra_trades: Mutex::new(Vec::new()),
            extra_unsupported_trades: Mutex::new(Vec::new()),
            extra_unsupported_positions: Mutex::new(Vec::new()),
            after_position_read: Mutex::new(None),
            during_margin_estimate: Mutex::new(None),
            margin_estimates: AtomicU64::new(0),
        });
        let engine = Arc::clone(&broker);
        hub.register_tick_observer(Arc::new(move |t| {
            let _ = engine
                .paper
                .on_market_tick(Exchange::NSE, "INFY", t.clone());
        }));
        prepare(&broker);
        let mut config =
            OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
        configure(&mut config);
        let mut actor_cfg = AccountActorConfig {
            calendar,
            ..AccountActorConfig::paper_default(ACCOUNT, config)
        };
        configure_actor(&mut actor_cfg);
        let (guard, _) = spawn_account_actor(
            actor_cfg,
            ledger,
            Arc::clone(&broker) as Arc<dyn BrokerAdapter>,
            Arc::clone(&hub),
            None,
        )
        .unwrap();
        let rig = Self {
            account: guard.handle(),
            broker,
            hub,
            _guard: guard,
        };
        rig.quote("1500.00");
        rig
    }

    pub fn quote(&self, last_price: &str) {
        self.hub
            .ingest_tick(tick(INFY, last_price, Utc::now()), Instant::now());
    }

    /// Runs `action` once, just after the broker has answered the next position read.
    pub fn after_position_read(&self, action: impl FnOnce() + Send + 'static) {
        *self.broker.after_position_read.lock().unwrap() = Some(Box::new(action));
    }

    /// Runs `action` once, while the broker works on the next margin estimate.
    pub fn during_margin_estimate(&self, action: impl FnOnce() + Send + 'static) {
        *self.broker.during_margin_estimate.lock().unwrap() = Some(Box::new(action));
    }

    pub async fn send(&self, command: IpcCommand) -> IpcResponse {
        self.account.execute("test".into(), command).await
    }

    pub async fn place(&self, change: impl FnOnce(&mut PlaceOrderParams)) -> IpcResponse {
        self.send(place(change)).await
    }

    pub async fn halt(&self) -> IpcResponse {
        self.send(IpcCommand::RiskHalt {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            note: None,
        })
        .await
    }

    pub async fn resume(&self) -> IpcResponse {
        self.send(IpcCommand::RiskResume {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            confirm: true,
            note: "checked".into(),
        })
        .await
    }

    pub async fn reconcile(&self) -> Value {
        let reply = self
            .send(IpcCommand::ReconcileNow {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            })
            .await;
        reply.data.expect("reconciled")
    }

    pub async fn risk_status(&self) -> Value {
        let reply = self
            .send(IpcCommand::RiskStatus {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            })
            .await;
        reply.data.expect("risk status")
    }

    pub async fn order_count(&self) -> u64 {
        let reply = self
            .send(IpcCommand::OrderList {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                open_only: false,
                limit: 1_000,
            })
            .await;
        reply.data.expect("orders")["count"].as_u64().unwrap()
    }
}

/// A confirmed intraday buy of 10 INFY at 1500, warnings accepted.
pub fn place(change: impl FnOnce(&mut PlaceOrderParams)) -> IpcCommand {
    let mut params = PlaceOrderParams {
        account_id: ACCOUNT.into(),
        mode: PAPER,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::MIS,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity: 10,
        price: Some(price("1500.00")),
        trigger_price: None,
        planned_stop_price: None,
        market_protection: None,
        role: OrderRole::Entry,
        request_id: None,
        confirm: true,
        confirm_warnings: true,
        override_note: Some("test".into()),
    };
    change(&mut params);
    IpcCommand::OrderPlace(Box::new(params))
}
