//! NFR-2 (Confirmation-to-Dispatch & Batched Halt Latency) & NFR-3 (3,000-Instrument Streaming
//! Scalability with 1,000 Open Positions & 5,000 Historical Orders) Permanent Benchmarks.

use chrono::{DateTime, Duration, TimeZone, Utc};
use om_broker::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    FetchBatch, HoldingSnapshot, MarginsSnapshot, MarketTick, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionsFetchResult, SegmentMargin, SessionInfo,
    TickFreshness, TickMode,
};
use om_domain::{
    BrokerOrderSnapshot, ClientTag, Exchange, MarketProtection, Money, OmConfig, Order, OrderEvent,
    OrderRole, OrderSource, OrderState, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_risk::{
    AccountExecutionContext, AccountExecutor, ExecutionCommand, ExecutionEvent,
    ExecutionStateProvider, HaltController, HaltReason, PaperBrokerAdapter, PaperEngineConfig,
    RiskAction, RiskEvaluationRequest, RiskMarketSnapshot, RiskOverrides, RiskPortfolioSnapshot,
    StopSnapshot, StopTime, SubmissionReceipt,
};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

/// These tests share one disk, so each must wait for the others or it measures them too.
fn run_alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn money(s: &str) -> Money {
    Money::from_str_exact(s).unwrap()
}

fn price(s: &str) -> Price {
    Price::from_str_exact(s).unwrap()
}

struct BenchStateProvider {
    portfolio: RiskPortfolioSnapshot,
    ltp: Price,
}

impl ExecutionStateProvider for BenchStateProvider {
    fn portfolio_snapshot(&self, now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        let mut p = self.portfolio.clone();
        if let Some(m) = p.margins.as_mut() {
            m.fetched_utc = now_utc;
        }
        p
    }

    fn market_snapshot(
        &self,
        _exchange: Exchange,
        _tradingsymbol: &str,
        _now_utc: DateTime<Utc>,
        _now_mono: Instant,
    ) -> RiskMarketSnapshot {
        RiskMarketSnapshot {
            last_price: Some(self.ltp),
            tick_freshness: TickFreshness::Fresh,
        }
    }
}

/// Records the moment the broker adapter is entered.
struct EntryProbe {
    inner: PaperBrokerAdapter,
    entered: Mutex<Option<Instant>>,
}

impl BrokerAdapter for EntryProbe {
    fn kind(&self) -> BrokerAdapterKind {
        self.inner.kind()
    }
    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        self.inner.session_info(now_utc)
    }
    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        self.inner.fetch_margins(now_utc)
    }
    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        self.inner.fetch_orders()
    }
    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        self.inner.fetch_trades()
    }
    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        self.inner.fetch_positions(now_utc)
    }
    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        self.inner.fetch_holdings()
    }
    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        *self.entered.lock().unwrap() = Some(Instant::now());
        self.inner.place_order(req)
    }
    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.inner.modify_order(req)
    }
    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.inner.cancel_order(req)
    }
}

fn pct_ms(sorted_us: &[u64], pct: f64) -> f64 {
    let idx = ((sorted_us.len() as f64) * pct).ceil() as usize;
    let clamped = idx.saturating_sub(1).min(sorted_us.len().saturating_sub(1));
    sorted_us[clamped] as f64 / 1000.0
}

#[test]
#[ignore = "timing: cargo test --release -p om-risk --test perf_nfr -- --ignored"]
fn nfr2_durable_admission_and_dispatch_latency_200_runs_within_budget() {
    let _alone = run_alone();
    let tmp = std::env::temp_dir().join(format!("om_nfr2_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("ledger.db");
    let anchor_path = tmp.join("audit.anchor");
    let now_utc = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap();

    let mut ledger = Ledger::open(
        &db_path,
        SecretString::new("nfr2-bench-key"),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: "ACC1".into(),
            label: "NFR2".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: money("10000000"),
            is_halted: false,
            halt_reason: None,
            updated_utc: now_utc,
        })
        .unwrap();

    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("10000000")),
        now_utc,
    );
    let probe = EntryProbe {
        inner: paper,
        entered: Mutex::new(None),
    };
    let ctx = AccountExecutionContext::new("ACC1", TradingMode::Paper, &probe, now_utc).unwrap();
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let mut executor = AccountExecutor::new(ctx, &cfg).unwrap();

    let provider = BenchStateProvider {
        portfolio: RiskPortfolioSnapshot {
            bod_capital: money("10000000"),
            is_halted: false,
            held_unknown_symbols: Vec::new(),
            realised_pnl: Money::ZERO,
            unrealised_pnl: Money::ZERO,
            margins: Some(MarginsSnapshot {
                equity: SegmentMargin {
                    enabled: true,
                    available_cash: money("10000000"),
                    collateral: Money::ZERO,
                    used_margin: money("10000"),
                    net_available: money("9990000"),
                },
                commodity: None,
                fetched_utc: now_utc,
            }),
            net_positions: Vec::new(),
            cnc_holdings: Vec::new(),
            working_orders: Vec::new(),
            orders_today_count: 0,
            recent_orders: Vec::new(),
        },
        ltp: price("1500"),
    };
    om_risk::recover_account(
        &mut executor,
        &mut ledger,
        &provider,
        &cfg,
        now_utc,
        Instant::now(),
    )
    .unwrap();

    let mut template: Option<RiskEvaluationRequest> = None;
    const WARMUP: u64 = 20;
    const MEASURED: u64 = 200;

    // Wall time from the confirmed request to each later point.
    let mut stages: [(&str, Vec<u64>); 9] = [
        ("submit() complete", Vec::new()),
        ("  admission write", Vec::new()),
        ("revalidation", Vec::new()),
        ("Submitting write", Vec::new()),
        ("CONFIRM -> BROKER ENTRY", Vec::new()),
        ("broker call", Vec::new()),
        ("outcome write", Vec::new()),
        ("dispatch_ready() complete", Vec::new()),
        ("end to end", Vec::new()),
    ];

    let base_mono = Instant::now();
    for i in 0..(WARMUP + MEASURED) {
        // Space synthetic monotonic timestamps by 200ms so 8/s cap isn't hit during pure processing benchmark.
        let step_mono = base_mono + StdDuration::from_millis(i * 200);
        let step_utc = now_utc + Duration::milliseconds((i * 200) as i64);

        let req = RiskEvaluationRequest {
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
            quantity: 1,
            price: Some(price("1485")),
            trigger_price: None,
            planned_stop_price: None,
            market_protection: None,
            estimated_order_margin: None,
            action: RiskAction::NewOrder,
            overrides: RiskOverrides::default(),
            now_utc: step_utc,
        };

        template.get_or_insert_with(|| req.clone());

        let t0 = Instant::now();
        let receipt = executor
            .submit(
                &mut ledger,
                ExecutionCommand::Place(Box::new(req)),
                &provider,
                &cfg,
                step_mono,
            )
            .unwrap();
        let submitted_us = t0.elapsed().as_micros() as u64;
        let admission_write_us = match receipt {
            SubmissionReceipt::Queued {
                admission_write_us, ..
            } => admission_write_us,
            other => panic!("expected Queued, got {other:?}"),
        };

        let batch = executor.dispatch_ready(&mut ledger, &provider, &cfg, step_utc, step_mono);
        let total_us = t0.elapsed().as_micros() as u64;
        assert_eq!(batch.events.len(), 1);
        let lat = match &batch.events[0] {
            ExecutionEvent::Acknowledged { latency, .. } => *latency,
            other => panic!("expected Acknowledged, got {other:?}"),
        };
        let entered = probe.entered.lock().unwrap().take().unwrap();
        let pre_broker_us = entered.duration_since(t0).as_micros() as u64;

        if i >= WARMUP {
            let sample = [
                submitted_us,
                admission_write_us,
                lat.revalidation_us,
                lat.submitting_write_us,
                pre_broker_us,
                lat.broker_call_us,
                lat.outcome_write_us,
                total_us - submitted_us,
                total_us,
            ];
            for ((_, values), us) in stages.iter_mut().zip(sample) {
                values.push(us);
            }
        }
    }

    eprintln!("NFR-2, {MEASURED} orders, file-backed WAL+FULL ledger with signed anchor:");
    for (name, values) in &mut stages {
        values.sort_unstable();
        eprintln!(
            "  {name:<28} median={:>6.2}ms p99={:>6.2}ms",
            pct_ms(values, 0.50),
            pct_ms(values, 0.99)
        );
    }

    // NFR-2: everything OM does between confirmation and the broker call.
    let pre_broker_p99 = pct_ms(&stages[4].1, 0.99);
    let budget_ms = if cfg!(debug_assertions) { 160.0 } else { 50.0 };
    assert!(
        pre_broker_p99 < budget_ms,
        "confirmation to broker entry p99={pre_broker_p99:.2}ms (budget {budget_ms}ms)"
    );

    // Cost of a queue full of orders that a tightened limit now refuses. Each refusal is saved.
    const REFUSED: u64 = 50;
    let step_utc = now_utc + Duration::hours(1);
    let step_mono = base_mono + StdDuration::from_secs(3_600);
    let mut provider = provider;
    for i in 0..REFUSED {
        let req = RiskEvaluationRequest {
            internal_id: Uuid::now_v7(),
            quantity: 1 + i,
            now_utc: step_utc,
            ..template.clone().unwrap()
        };
        executor
            .submit(
                &mut ledger,
                ExecutionCommand::Place(Box::new(req)),
                &provider,
                &cfg,
                step_mono,
            )
            .unwrap();
    }
    assert_eq!(
        executor.queue_stats(step_mono).total_queued() as u64,
        REFUSED
    );
    provider.portfolio.is_halted = true;
    let start = Instant::now();
    let batch = executor.dispatch_ready(&mut ledger, &provider, &cfg, step_utc, step_mono);
    let drain_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(batch.events.len() as u64, REFUSED);
    assert!(batch
        .events
        .iter()
        .all(|e| matches!(e, ExecutionEvent::DroppedAtDequeue { .. })));
    eprintln!("  {REFUSED} refused orders drained in {drain_ms:.1}ms");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Cost of saving the whole Paper Engine state on every order and fill. The save grows with
/// history, which is why a journal is listed as open work before long-running paper sessions.
#[test]
#[ignore = "timing: cargo test --release -p om-risk --test perf_nfr -- --ignored"]
fn nfr2_paper_engine_with_persistence_and_active_matching() {
    let _alone = run_alone();
    let tmp = std::env::temp_dir().join(format!("om_paper_perf_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let t0 = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap();
    for history in [0u64, 2_000] {
        let paper = PaperBrokerAdapter::new(
            PaperEngineConfig::with_capital("ACC1", money("500000000")),
            t0,
        );
        paper.on_market_tick(Exchange::NSE, "INFY", ltp_tick("1500", t0));
        for _ in 0..history {
            paper
                .place_order(&paper_order(OrderType::Market, None))
                .unwrap();
        }
        let path = tmp.join(format!("paper_{history}.json"));
        let paper = paper.with_auto_save_path(&path).unwrap();

        let (mut place_us, mut fill_us) = (Vec::new(), Vec::new());
        for i in 0..50i64 {
            // Each order rests, then the next tick fills it, so both steps save.
            let start = Instant::now();
            paper
                .place_order(&paper_order(OrderType::Limit, Some("1490")))
                .unwrap();
            place_us.push(start.elapsed().as_micros() as u64);
            let ts = t0 + Duration::milliseconds(i * 2 + 1);
            let start = Instant::now();
            let fills = paper.on_market_tick(Exchange::NSE, "INFY", ltp_tick("1489", ts));
            fill_us.push(start.elapsed().as_micros() as u64);
            assert_eq!(fills.len(), 1);
            let ts = ts + Duration::milliseconds(1);
            paper.on_market_tick(Exchange::NSE, "INFY", ltp_tick("1500", ts));
        }
        assert_eq!(paper.durability_error(), None);
        place_us.sort_unstable();
        fill_us.sort_unstable();
        let place_p99 = pct_ms(&place_us, 0.99);
        eprintln!(
            "Paper Engine saving every change, {history} earlier fills, {} KiB: \
             place median={:.2}ms p99={place_p99:.2}ms, fill tick median={:.2}ms p99={:.2}ms",
            std::fs::metadata(&path).unwrap().len() / 1024,
            pct_ms(&place_us, 0.50),
            pct_ms(&fill_us, 0.50),
            pct_ms(&fill_us, 0.99),
        );
        if history == 0 {
            let budget_ms = if cfg!(debug_assertions) { 150.0 } else { 50.0 };
            assert!(
                place_p99 < budget_ms,
                "place with save p99={place_p99:.2}ms"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

fn paper_order(order_type: OrderType, limit: Option<&str>) -> PlaceOrderRequest {
    PlaceOrderRequest {
        internal_id: Uuid::now_v7(),
        client_tag: ClientTag::generate(OrderRole::Entry),
        source: OrderSource::Ui,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::MIS,
        order_type,
        validity: Validity::Day,
        quantity: 1,
        price: limit.map(price),
        trigger_price: None,
        market_protection: limit.is_none().then_some(MarketProtection::Auto),
        confirm: true,
    }
}

fn ltp_tick(ltp: &str, received_utc: DateTime<Utc>) -> MarketTick {
    MarketTick {
        instrument_token: 408065,
        mode: TickMode::Ltp,
        tradable: true,
        last_price: price(ltp),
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
        received_utc,
    }
}

#[test]
#[ignore = "timing: cargo test --release -p om-risk --test perf_nfr -- --ignored"]
fn nfr2_batched_50_order_halt_completes_under_budget() {
    let _alone = run_alone();
    let tmp = std::env::temp_dir().join(format!("om_halt50_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("ledger.db");
    let anchor_path = tmp.join("audit.anchor");
    let now_utc = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap();
    let now_mono = Instant::now();

    let mut ledger = Ledger::open(
        &db_path,
        SecretString::new("halt50-bench-key"),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: "ACC1".into(),
            label: "Halt50".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: money("10000000"),
            is_halted: false,
            halt_reason: None,
            updated_utc: now_utc,
        })
        .unwrap();

    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("10000000")),
        now_utc,
    );
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let ctx = AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now_utc).unwrap();
    let mut executor = AccountExecutor::new(ctx, &cfg).unwrap();

    let mut orders = Vec::with_capacity(50);
    for i in 0..50u64 {
        let mut ord = Order::new_draft(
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
            1,
            Some(price(&format!("{}", 1400 + (i % 20)))),
            None,
            None,
            None,
            None,
            now_utc,
        )
        .unwrap();
        ledger
            .save_order_transition(&mut ord, None, "Draft", "{}", now_utc)
            .unwrap();
        ord.apply(OrderEvent::BeginRiskCheck, now_utc).unwrap();
        ord.apply(OrderEvent::RiskPassedAndDequeued, now_utc)
            .unwrap();
        let ack = paper
            .place_order(&PlaceOrderRequest {
                internal_id: ord.internal_id,
                client_tag: ord.client_tag.clone(),
                source: OrderSource::Ui,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::CNC,
                order_type: OrderType::Limit,
                validity: Validity::Day,
                quantity: 1,
                price: ord.price,
                trigger_price: None,
                market_protection: None,
                confirm: true,
            })
            .unwrap();
        ord.apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: ack.broker_order_id,
                sub_status: Some("OPEN".into()),
            },
            now_utc,
        )
        .unwrap();
        ledger
            .save_order_transition(&mut ord, Some(OrderState::Draft), "Ack", "{}", now_utc)
            .unwrap();
        orders.push(ord);
    }

    let t0 = Instant::now();
    let report = HaltController::trigger_halt(
        &mut executor,
        &mut ledger,
        HaltReason::ManualOperator {
            note: Some("50-order batched halt benchmark".into()),
        },
        StopSnapshot {
            last_known: &[],
            positions: &[],
            holdings: &[],
        },
        StopTime {
            utc: now_utc,
            mono: now_mono,
        },
    );
    let halt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "NFR-2 batched 50-order Halt (WAL+FULL+1 anchor sync): {halt_ms:.2}ms (outcomes={}, ledger_errs={})",
        report.order_outcomes.len(),
        report.ledger_errors.len()
    );

    assert!(report.halt_persisted);
    assert_eq!(report.order_outcomes.len(), 50);
    assert!(report.ledger_errors.is_empty());
    let budget_ms = if cfg!(debug_assertions) { 150.0 } else { 50.0 };
    assert!(
        halt_ms < budget_ms,
        "batched 50-order Halt took {halt_ms:.2}ms (budget {budget_ms}ms)"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "timing: cargo test --release -p om-risk --test perf_nfr -- --ignored"]
fn nfr3_paper_engine_3000_ticks_with_1000_open_positions_and_5000_historical_orders_stays_o1() {
    let _alone = run_alone();
    let t0 = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("500000000")),
        t0,
    );
    let mk_tick = |tok: u64, ltp: &str, ts: chrono::DateTime<Utc>| MarketTick {
        instrument_token: tok,
        mode: TickMode::Ltp,
        tradable: true,
        last_price: price(ltp),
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
        received_utc: ts,
    };

    paper.on_market_tick(Exchange::NSE, "INFY", mk_tick(408065, "1500", t0));

    // Populate 1,000 open positions across distinct symbols (tests positions_by_symbol O(1) MTM index!).
    for i in 0..1000u64 {
        let sym = format!("POS{i}");
        paper.on_market_tick(Exchange::NSE, &sym, mk_tick(50_000 + i, "100", t0));
        paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: OrderSource::Ui,
                exchange: Exchange::NSE,
                tradingsymbol: sym,
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Market,
                validity: Validity::Day,
                quantity: 1,
                price: None,
                trigger_price: None,
                market_protection: Some(MarketProtection::Auto),
                confirm: true,
            })
            .unwrap();
    }

    // Populate 5,000 terminal historical IOC orders (immediately terminal).
    for _ in 0..5000 {
        paper
            .place_order(&PlaceOrderRequest {
                internal_id: Uuid::now_v7(),
                client_tag: ClientTag::generate(OrderRole::Entry),
                source: OrderSource::Ui,
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                side: Side::Buy,
                product: Product::MIS,
                order_type: OrderType::Limit,
                validity: Validity::Ioc,
                quantity: 1,
                price: Some(price("1400")),
                trigger_price: None,
                market_protection: None,
                confirm: true,
            })
            .unwrap();
    }

    // Dispatch 3,000 ticks: 1,000 hitting open positions (MTM update) + 2,000 unrelated symbols!
    let start = Instant::now();
    for i in 0..3000u64 {
        let ts = t0 + Duration::milliseconds(i as i64);
        let (tok, sym) = if i < 1000 {
            (50_000 + i, format!("POS{i}"))
        } else {
            (100_000 + i, format!("SYM{i}"))
        };
        paper.on_market_tick(Exchange::NSE, &sym, mk_tick(tok, "105", ts));
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "NFR-3 Paper Engine 3,000 ticks with 1,000 open positions + 5,000 historical orders: {elapsed_ms:.2}ms"
    );

    let budget_ms = if cfg!(debug_assertions) { 500.0 } else { 50.0 };
    assert!(
        elapsed_ms < budget_ms,
        "indexed tick processing took {elapsed_ms:.2}ms (budget {budget_ms}ms)"
    );
}
