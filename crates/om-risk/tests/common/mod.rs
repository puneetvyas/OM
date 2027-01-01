//! Helpers shared by the `om-risk` integration tests.
#![allow(dead_code)]

use chrono::{DateTime, TimeZone, Utc};
use om_broker::{
    BrokerAdapter, MarginsSnapshot, MarketTick, PlaceOrderRequest, SegmentMargin, TickFreshness,
    TickMode,
};
use om_domain::{
    map_broker_status, Exchange, MarketProtection, Money, OmConfig, Order, OrderEvent, OrderRole,
    OrderSource, OrderState, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_risk::{
    AccountExecutor, ExecutionStateProvider, PaperBrokerAdapter, RiskAction, RiskEvaluationRequest,
    RiskMarketSnapshot, RiskOverrides, RiskPortfolioSnapshot,
};
use om_storage::{AccountRecord, Ledger, SecretString};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use uuid::Uuid;

pub fn default_config() -> OmConfig {
    let raw = include_str!("../../../../config/defaults.toml");
    OmConfig::from_toml_str(raw).expect("defaults.toml valid")
}

pub fn money(s: &str) -> Money {
    Money::from_str_exact(s).expect("valid money")
}

pub fn price(s: &str) -> Price {
    Price::from_str_exact(s).expect("valid price")
}

pub fn sample_utc() -> DateTime<Utc> {
    // 2026-07-15 10:00:00 IST = 04:30:00 UTC (normal Wednesday NSE trading session)
    Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap()
}

pub fn base_portfolio() -> RiskPortfolioSnapshot {
    RiskPortfolioSnapshot {
        bod_capital: money("1000000"),
        is_halted: false,
        held_unknown_symbols: Vec::new(),
        realised_pnl: Money::ZERO,
        unrealised_pnl: Money::ZERO,
        margins: Some(MarginsSnapshot {
            equity: SegmentMargin {
                enabled: true,
                available_cash: money("1000000"),
                collateral: Money::ZERO,
                used_margin: money("100000"),
                net_available: money("900000"),
            },
            commodity: Some(SegmentMargin {
                enabled: true,
                available_cash: money("500000"),
                collateral: Money::ZERO,
                used_margin: money("50000"),
                net_available: money("450000"),
            }),
            fetched_utc: sample_utc(),
        }),
        net_positions: Vec::new(),
        cnc_holdings: Vec::new(),
        working_orders: Vec::new(),
        orders_today_count: 10,
        recent_orders: Vec::new(),
    }
}

pub fn fresh_market(ltp: &str) -> RiskMarketSnapshot {
    RiskMarketSnapshot {
        last_price: Some(price(ltp)),
        tick_freshness: TickFreshness::Fresh,
    }
}

pub fn base_equity_req(qty: u64, limit_price: &str) -> RiskEvaluationRequest {
    RiskEvaluationRequest {
        internal_id: Uuid::now_v7(),
        request_id: None,
        account_id: "ACC1".into(),
        mode: TradingMode::Paper,
        source: OrderSource::Ui,
        role: OrderRole::Entry,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: 408065,
        underlying: "INFY".into(),
        is_option: false,
        contract_multiplier: Decimal::ONE,
        side: Side::Buy,
        product: Product::CNC,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity: qty,
        price: Some(price(limit_price)),
        trigger_price: None,
        planned_stop_price: None,
        market_protection: None,
        estimated_order_margin: None,
        action: RiskAction::NewOrder,
        overrides: RiskOverrides::default(),
        now_utc: sample_utc(),
    }
}

pub fn make_tick(token: u64, ltp: &str, now: DateTime<Utc>) -> MarketTick {
    MarketTick {
        instrument_token: token,
        mode: TickMode::Quote,
        tradable: true,
        last_price: price(ltp),
        last_traded_qty: Some(10),
        average_traded_price: Some(price(ltp)),
        volume_traded: Some(10_000),
        total_buy_qty: Some(5000),
        total_sell_qty: Some(5000),
        open: Some(price(ltp)),
        high: Some(price(ltp)),
        low: Some(price(ltp)),
        close: Some(price(ltp)),
        oi: None,
        oi_day_high: None,
        oi_day_low: None,
        last_trade_time_utc: Some(now),
        exchange_timestamp_utc: Some(now),
        depth_buy: Vec::new(),
        depth_sell: Vec::new(),
        received_utc: now,
    }
}

pub fn open_test_ledger_with_account(account_id: &str) -> Ledger {
    let mut ledger =
        Ledger::open_in_memory(SecretString::new("phase1c-test-hmac-key"), None).unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: account_id.into(),
            label: "Primary Paper".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: money("1000000"),
            is_halted: false,
            halt_reason: None,
            updated_utc: sample_utc(),
        })
        .unwrap();
    ledger
}

#[derive(Clone)]
pub struct MutableStateProvider {
    pub portfolio: Arc<Mutex<RiskPortfolioSnapshot>>,
    markets: Arc<Mutex<BTreeMap<String, RiskMarketSnapshot>>>,
    default_market: Arc<Mutex<RiskMarketSnapshot>>,
}

impl MutableStateProvider {
    pub fn new(portfolio: RiskPortfolioSnapshot, default_market: RiskMarketSnapshot) -> Self {
        Self {
            portfolio: Arc::new(Mutex::new(portfolio)),
            markets: Arc::new(Mutex::new(BTreeMap::new())),
            default_market: Arc::new(Mutex::new(default_market)),
        }
    }

    pub fn set_market(&self, sym: &str, snap: RiskMarketSnapshot) {
        self.markets
            .lock()
            .unwrap()
            .insert(sym.to_ascii_uppercase(), snap);
    }

    pub fn set_default_market(&self, snap: RiskMarketSnapshot) {
        *self.default_market.lock().unwrap() = snap;
    }
}

impl ExecutionStateProvider for MutableStateProvider {
    fn portfolio_snapshot(&self, _now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        self.portfolio.lock().unwrap().clone()
    }

    fn market_snapshot(
        &self,
        _exchange: Exchange,
        tradingsymbol: &str,
        _now_utc: DateTime<Utc>,
        _now_mono: Instant,
    ) -> RiskMarketSnapshot {
        self.markets
            .lock()
            .unwrap()
            .get(&tradingsymbol.to_ascii_uppercase())
            .cloned()
            .unwrap_or_else(|| self.default_market.lock().unwrap().clone())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn make_persisted_live_order(
    ledger: &mut Ledger,
    paper: &PaperBrokerAdapter,
    sym: &str,
    tok: u64,
    side: Side,
    product: Product,
    role: OrderRole,
    otype: OrderType,
    qty: u64,
    lim: Option<&str>,
    trig: Option<&str>,
) -> Order {
    let mp = matches!(otype, OrderType::Market | OrderType::StopLossMarket)
        .then_some(MarketProtection::Auto);
    let mut ord = Order::new_draft(
        "ACC1",
        TradingMode::Paper,
        OrderSource::Ui,
        role,
        Exchange::NSE,
        sym,
        tok,
        side,
        product,
        otype,
        Validity::Day,
        qty,
        lim.map(price),
        trig.map(price),
        mp,
        None,
        None,
        sample_utc(),
    )
    .unwrap();
    ledger
        .save_order_transition(&mut ord, None, "Draft", "{}", sample_utc())
        .unwrap();
    ord.apply(OrderEvent::BeginRiskCheck, sample_utc()).unwrap();
    ord.apply(OrderEvent::RiskPassedAndDequeued, sample_utc())
        .unwrap();
    let ack = paper
        .place_order(&PlaceOrderRequest {
            internal_id: ord.internal_id,
            client_tag: ord.client_tag.clone(),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: sym.into(),
            side,
            product,
            order_type: otype,
            validity: Validity::Day,
            quantity: qty,
            price: lim.map(price),
            trigger_price: trig.map(price),
            market_protection: mp,
            confirm: true,
        })
        .unwrap();
    ord.apply(
        OrderEvent::BrokerAcknowledged {
            broker_order_id: ack.broker_order_id,
            sub_status: Some("OPEN".into()),
        },
        sample_utc(),
    )
    .unwrap();
    ledger
        .save_order_transition(&mut ord, Some(OrderState::Draft), "Ack", "{}", sample_utc())
        .unwrap();
    ord
}

/// Copies the Paper Engine's order book into the ledger, as the Phase 1D reconciler will.
pub fn sync_ledger_from_paper(ledger: &mut Ledger, paper: &PaperBrokerAdapter, now: DateTime<Utc>) {
    let book = paper.fetch_orders().unwrap().items;
    for mut order in ledger.load_open_orders("ACC1", TradingMode::Paper).unwrap() {
        let Some(snap) = book
            .iter()
            .find(|b| b.tag.as_deref() == Some(order.client_tag.as_str()))
        else {
            continue;
        };
        let broker_order_id = snap.broker_order_id.clone();
        let from = order.state;
        let event = match map_broker_status(&snap.status, snap.quantity, snap.filled_quantity).state
        {
            OrderState::Acknowledged if order.broker_order_id.is_none() => {
                OrderEvent::BrokerAcknowledged {
                    broker_order_id,
                    sub_status: None,
                }
            }
            OrderState::PartiallyFilled | OrderState::Filled => OrderEvent::TradeFill {
                broker_order_id,
                cumulative_filled: snap.filled_quantity,
            },
            OrderState::PartiallyCancelled => OrderEvent::ClosedPartialCancelled {
                broker_order_id,
                cumulative_filled: snap.filled_quantity,
                reason: "Cancelled".into(),
            },
            OrderState::NotFilled => OrderEvent::ClosedZeroFill {
                broker_order_id: Some(broker_order_id),
                plain_reason: "Cancelled".into(),
                raw_reason: None,
            },
            _ => continue,
        };
        order.apply(event, now).unwrap();
        ledger
            .save_order_transition(&mut order, Some(from), "TestBrokerSync", "{}", now)
            .unwrap();
    }
}

/// Completes startup recovery, which every executor needs before it accepts orders.
pub fn recover_on_start(exec: &mut AccountExecutor<'_>, ledger: &mut Ledger, cfg: &OmConfig) {
    let provider = MutableStateProvider::new(base_portfolio(), fresh_market("1500"));
    om_risk::recover_account(exec, ledger, &provider, cfg, sample_utc(), Instant::now()).unwrap();
}
