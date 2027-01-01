use super::*;
use crate::gate::{
    GateAdmission, RiskAction, RiskEvaluationRequest, RiskGate, RiskMarketSnapshot, RiskOverrides,
    RiskPortfolioSnapshot, SymbolPositionSummary,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use om_broker::{MarginsSnapshot, SegmentMargin, TickFreshness};
use om_domain::{
    Exchange, Money, Order, OrderEvent, OrderSource, OrderType, Price, Product, Side, TradingMode,
    Validity,
};
use om_storage::{AccountRecord, Ledger, SecretString};
use rust_decimal::Decimal;

fn config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap()
}

fn start_utc() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap()
}

fn money(s: &str) -> Money {
    Money::from_str_exact(s).unwrap()
}

type ApprovedOrderPair = (crate::gate::ApprovedOrder, Order);

/// Passes one INFY order through the real gate. Exits are strictly risk reducing because the
/// portfolio is long 100.
fn approve(side: Side, role: OrderRole, quantity: u64, mono: Instant) -> (ApprovedOrderPair, Uuid) {
    let price = Some(Price::from_str_exact("1500").unwrap());
    let mut order = Order::new_draft(
        "ACC1",
        TradingMode::Paper,
        OrderSource::Ui,
        role,
        Exchange::NSE,
        "INFY",
        408065,
        side,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        quantity,
        price,
        None,
        None,
        None,
        None,
        start_utc(),
    )
    .unwrap();
    let request = RiskEvaluationRequest {
        internal_id: order.internal_id,
        request_id: None,
        account_id: "ACC1".into(),
        mode: TradingMode::Paper,
        source: OrderSource::Ui,
        role,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: 408065,
        underlying: "INFY".into(),
        is_option: false,
        contract_multiplier: Decimal::ONE,
        side,
        product: Product::CNC,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity,
        price,
        trigger_price: None,
        planned_stop_price: None,
        market_protection: None,
        estimated_order_margin: None,
        action: RiskAction::NewOrder,
        overrides: RiskOverrides::default(),
        now_utc: start_utc(),
    };
    let portfolio = RiskPortfolioSnapshot {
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
                used_margin: Money::ZERO,
                net_available: money("1000000"),
            },
            commodity: None,
            fetched_utc: start_utc(),
        }),
        net_positions: vec![SymbolPositionSummary {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            underlying: "INFY".into(),
            product: Product::CNC,
            net_qty: 100,
            exposure: money("150000"),
        }],
        cnc_holdings: Vec::new(),
        working_orders: Vec::new(),
        orders_today_count: 0,
        recent_orders: Vec::new(),
    };
    let market = RiskMarketSnapshot {
        last_price: price,
        tick_freshness: TickFreshness::Fresh,
    };
    let mut ledger = Ledger::open_in_memory(SecretString::new("queue-test-key"), None).unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: "ACC1".into(),
            label: "Test".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: money("1000000"),
            is_halted: false,
            halt_reason: None,
            updated_utc: start_utc(),
        })
        .unwrap();
    let approved = match RiskGate::evaluate_and_approve(
        &ledger,
        request,
        &portfolio,
        &market,
        &config(),
        mono,
    )
    .unwrap()
    {
        GateAdmission::Approved { approved, .. } => *approved,
        GateAdmission::NotApproved { evaluation, .. } => panic!("{}", evaluation.summary_reason()),
    };
    order
        .apply(OrderEvent::BeginRiskCheck, start_utc())
        .unwrap();
    let id = order.internal_id;
    ((approved, order), id)
}

fn admitted(side: Side, role: OrderRole, mono: Instant) -> AdmittedOrder {
    let ((approved, order), _) = approve(side, role, 10, mono);
    AdmittedOrder::bind(approved, order).unwrap()
}

fn entry(mono: Instant) -> AdmittedOrder {
    admitted(Side::Buy, OrderRole::Entry, mono)
}

fn queue() -> RateLimitQueue {
    RateLimitQueue::from_config(&config()).unwrap()
}

#[test]
fn approval_cannot_be_bound_to_an_order_with_other_terms() {
    // Round 3 P0-1: quantity 1 was approved and quantity 100 reached the broker.
    let ((approved, mut order), id) = approve(Side::Buy, OrderRole::Entry, 1, Instant::now());
    order.quantity = 100;
    let err = AdmittedOrder::bind(approved.clone(), order.clone()).unwrap_err();
    assert_eq!(err.internal_id, id);

    order.quantity = 1;
    order.price = Some(Price::from_str_exact("1501").unwrap());
    assert!(AdmittedOrder::bind(approved.clone(), order.clone()).is_err());

    order.price = approved.request().price;
    let bound = AdmittedOrder::bind(approved, order).unwrap();
    assert_eq!(bound.place_request().quantity, 1);
}

#[test]
fn changed_ledger_row_no_longer_matches_the_admitted_order() {
    let admitted = entry(Instant::now());
    let mut row = admitted.order().clone();
    assert!(admitted.verify_persisted(&row).is_ok());
    row.quantity = 100;
    assert!(admitted.verify_persisted(&row).is_err());
    row.quantity = 10;
    row.version += 1;
    assert!(admitted.verify_persisted(&row).is_err());
}

#[test]
fn full_entry_lane_leaves_room_for_exits_which_go_first() {
    let t0 = Instant::now();
    let mut q = queue();
    for _ in 0..RateLimitQueue::MAX_ENTRY_QUEUE_DEPTH {
        q.enqueue(entry(t0)).unwrap();
    }
    assert!(matches!(
        q.enqueue(entry(t0)),
        Err(RateLimitError::QueueFull { lane: "entry", .. })
    ));
    let stop = admitted(Side::Sell, OrderRole::ExitOrStop, t0);
    let flatten = admitted(Side::Sell, OrderRole::Flatten, t0);
    let (stop_id, flatten_id) = (stop.internal_id(), flatten.internal_id());
    q.enqueue(stop).unwrap();
    q.enqueue(flatten).unwrap();

    for expected in [flatten_id, stop_id] {
        assert_eq!(q.pop_next().unwrap().internal_id(), expected);
    }
    assert_eq!(
        q.purge_entries().len(),
        RateLimitQueue::MAX_ENTRY_QUEUE_DEPTH
    );
    assert_eq!(q.total_queued(), 0);
}

#[test]
fn capacity_recovers_after_a_second() {
    let t0 = Instant::now();
    let mut q = queue();
    for _ in 0..8 {
        q.record_mutation(t0);
    }
    assert_eq!(q.saturated(t0), Some(RateLimitWaitReason::PerSecondCap));
    let later = t0 + StdDuration::from_secs(2);
    assert_eq!(q.saturated(later), None);
    assert_eq!(q.available_slots(later), 8);
}

#[test]
fn per_minute_cap_blocks_the_401st_mutation() {
    let t0 = Instant::now();
    let mut q = queue();
    for sec in 0..50 {
        for _ in 0..8 {
            q.record_mutation(t0 + StdDuration::from_secs(sec));
        }
    }
    let t51 = t0 + StdDuration::from_secs(51);
    assert_eq!(q.saturated(t51), Some(RateLimitWaitReason::PerMinuteCap));
}

#[test]
fn taking_an_order_spends_nothing_and_returning_it_keeps_its_place() {
    let t0 = Instant::now();
    let mut q = queue();
    let (first, second) = (entry(t0), entry(t0));
    let first_id = first.internal_id();
    q.enqueue(first).unwrap();
    q.enqueue(second).unwrap();
    let unsent = q.pop_next().unwrap();
    q.return_unsent(unsent);
    assert_eq!(q.pop_next().unwrap().internal_id(), first_id);
    assert_eq!(q.available_slots(t0), 8);
}

#[test]
fn deadline_uses_both_clocks_and_policy_can_only_shorten_it() {
    let t0 = Instant::now();
    let order = entry(t0); // approved with the default 5 s deadline
    let check = |policy, utc_ms, mono_ms| {
        order
            .check_deadline(
                policy,
                start_utc() + Duration::milliseconds(utc_ms),
                t0 + StdDuration::from_millis(mono_ms),
            )
            .is_ok()
    };
    assert!(check(5, 5_000, 5_000));
    assert!(!check(5, 5_001, 0), "the machine slept");
    assert!(!check(5, -3_600_000, 5_001), "the wall clock moved back");
    assert!(
        !check(60, 5_001, 5_001),
        "a longer policy does not extend it"
    );
    assert!(!check(1, 1_001, 1_001), "a shorter policy applies at once");
}

#[test]
fn tightened_caps_apply_to_the_existing_queue() {
    let t0 = Instant::now();
    let mut q = queue();
    for _ in 0..3 {
        q.record_mutation(t0);
    }
    let mut cfg = config();
    cfg.risk.internal_max_orders_per_sec = 3;
    q.sync_limits(&cfg).unwrap();
    assert_eq!(q.saturated(t0), Some(RateLimitWaitReason::PerSecondCap));
}
