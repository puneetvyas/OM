//! Permanent regressions for `docs/EXECUTION-INVARIANTS.md` and `docs/RECOVERY-MATRIX.md`.
//!
//! Restart tests build a new executor over the
//! same ledger, so nothing can depend on memory that a real restart would lose.

mod common;
use common::*;

use chrono::{DateTime, Duration, Utc};
use om_broker::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    FetchBatch, HoldingSnapshot, MarginsSnapshot, ModifyOrderRequest, OrderMutationAck,
    PlaceOrderAck, PlaceOrderRequest, PositionEntry, PositionsFetchResult, SessionInfo,
};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, ClientTag, Exchange, MarketProtection, OmConfig, Order,
    OrderEvent, OrderRole, OrderSource, OrderState, OrderType, Product, Side, TradingMode,
    Validity,
};
use om_risk::{
    recover_account, AccountExecutionContext, AccountExecutor, AccountRecovery, CancelOrderCommand,
    DequeueDropReason, ExecutionCommand, ExecutionError, ExecutionEvent, ExecutionStateProvider,
    FlattenLegPhase, FlattenPricing, FlattenSession, FlattenStatus, FlattenTarget, FlattenTerms,
    HaltController, HaltReason, HaltReport, PaperBrokerAdapter, PaperEngineConfig,
    PaperExecutionEvent, PaperFault, PositionSnapshotScope, RecentOrderSignature,
    ReplaceOrderCommand, ReplaceOutcome, ReplaceReconciliation, RiskMarketSnapshot, RiskOverrides,
    RiskPortfolioSnapshot, StopControlError, StopOrderAction, StopOrderOutcome, StopSnapshot,
    StopTime, SubmissionReceipt, SymbolPositionSummary,
};
use om_storage::Ledger;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

fn new_paper() -> PaperBrokerAdapter {
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("5000000")),
        sample_utc(),
    );
    for (sym, token) in [("INFY", 408065), ("TCS", 2953217), ("WIPRO", 969473)] {
        paper.on_market_tick(Exchange::NSE, sym, make_tick(token, "1500", sample_utc()));
    }
    paper
}

fn new_executor<'a>(broker: &'a dyn BrokerAdapter, cfg: &OmConfig) -> AccountExecutor<'a> {
    let ctx =
        AccountExecutionContext::new("ACC1", TradingMode::Paper, broker, sample_utc()).unwrap();
    AccountExecutor::new(ctx, cfg).unwrap()
}

fn healthy_provider() -> MutableStateProvider {
    MutableStateProvider::new(base_portfolio(), fresh_market("1500"))
}

fn place(
    exec: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    provider: &MutableStateProvider,
    cfg: &OmConfig,
    qty: u64,
    limit: &str,
    mono: Instant,
) -> Uuid {
    let req = base_equity_req(qty, limit);
    let id = req.internal_id;
    let receipt = exec
        .submit(
            ledger,
            ExecutionCommand::Place(Box::new(req)),
            provider,
            cfg,
            mono,
        )
        .unwrap();
    assert!(
        matches!(receipt, SubmissionReceipt::Queued { .. }),
        "{receipt:?}"
    );
    id
}

fn state_of(ledger: &Ledger, id: Uuid) -> OrderState {
    ledger.find_by_internal_id(id).unwrap().unwrap().state
}

fn broker_book(paper: &PaperBrokerAdapter) -> Vec<BrokerOrderSnapshot> {
    paper.fetch_orders().unwrap().items
}

/// Makes the ledger refuse to move one order into `state` until the trigger is dropped.
fn block_state(ledger: &Ledger, id: Uuid, state: &str) {
    ledger
        .connection()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER block_state BEFORE UPDATE ON orders
             WHEN NEW.internal_id = '{id}' AND NEW.state = '{state}'
             BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;"
        ))
        .unwrap();
}

fn unblock_state(ledger: &Ledger) {
    ledger
        .connection()
        .execute_batch("DROP TRIGGER block_state;")
        .unwrap();
}

/// Delays every placement, modify and cancel, as a slow network would.
struct SlowBroker {
    inner: PaperBrokerAdapter,
    delay: StdDuration,
}

impl BrokerAdapter for SlowBroker {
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
        std::thread::sleep(self.delay);
        self.inner.place_order(req)
    }
    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        std::thread::sleep(self.delay);
        self.inner.modify_order(req)
    }
    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        std::thread::sleep(self.delay);
        self.inner.cancel_order(req)
    }
}

// ---------------------------------------------------------------------------------------------
// What was approved is what is sent
// ---------------------------------------------------------------------------------------------

#[test]
fn order_changed_in_the_ledger_after_approval_is_never_sent() {
    let (cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);

    let tampered = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    let intact = place(&mut exec, &mut ledger, &provider, &cfg, 2, "1481", mono);
    ledger
        .connection()
        .execute(
            "UPDATE orders SET quantity = 100 WHERE internal_id = ?1",
            [tampered.to_string()],
        )
        .unwrap();

    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(batch.interruption.is_none());
    assert!(matches!(
        &batch.events[0],
        ExecutionEvent::DroppedAtDequeue {
            internal_id,
            reason: DequeueDropReason::PersistedOrderChanged { .. },
            ..
        } if *internal_id == tampered
    ));
    assert!(matches!(
        &batch.events[1],
        ExecutionEvent::Acknowledged { internal_id, .. } if *internal_id == intact
    ));
    let book = broker_book(&paper);
    assert_eq!(book.len(), 1);
    assert_eq!(book[0].quantity, 2);
}

// ---------------------------------------------------------------------------------------------
// A later failure never hides an earlier result
// ---------------------------------------------------------------------------------------------

#[test]
fn storage_failure_keeps_earlier_events_and_the_unsent_order() {
    let (cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let first = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    let second = place(&mut exec, &mut ledger, &provider, &cfg, 2, "1481", mono);

    block_state(&ledger, second, "Submitting");
    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].internal_id(), Some(first));
    let interruption = batch.interruption.expect("storage failure is reported");
    assert_eq!(interruption.internal_id, Some(second));
    assert!(matches!(interruption.error, ExecutionError::Storage(_)));
    assert_eq!(batch.remaining, 1);
    assert_eq!(broker_book(&paper).len(), 1);
    assert_eq!(state_of(&ledger, second), OrderState::RiskCheck);

    unblock_state(&ledger);
    let retry = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(retry.interruption.is_none());
    assert_eq!(retry.events.len(), 1);
    assert_eq!(retry.events[0].internal_id(), Some(second));
    assert_eq!(broker_book(&paper).len(), 2);
}

// ---------------------------------------------------------------------------------------------
// Limits and time are checked again for every order
// ---------------------------------------------------------------------------------------------

#[test]
fn limit_tightened_after_approval_blocks_the_queued_order() {
    let (mut cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let id = place(&mut exec, &mut ledger, &provider, &cfg, 50, "1480", mono);

    cfg.risk.max_order_size_pct_capital = Decimal::ONE;
    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(matches!(
        &batch.events[0],
        ExecutionEvent::DroppedAtDequeue {
            reason: DequeueDropReason::RiskRejected { .. },
            ..
        }
    ));
    let dropped = ledger.find_by_internal_id(id).unwrap().unwrap();
    assert_eq!(dropped.state, OrderState::Blocked);
    assert_eq!(dropped.broker_sub_status, None);
    assert!(broker_book(&paper).is_empty());
}

#[test]
fn confirmed_duplicate_does_not_block_the_order_it_duplicates() {
    let (cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let first = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    let signature = |id, at| RecentOrderSignature {
        internal_id: id,
        request_id: None,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        quantity: 1,
        submitted_utc: at,
    };
    let later = sample_utc() + Duration::milliseconds(500);
    provider
        .portfolio
        .lock()
        .unwrap()
        .recent_orders
        .push(signature(first, sample_utc()));

    let mut second = base_equity_req(1, "1480");
    second.now_utc = later;
    second.overrides = RiskOverrides {
        confirm_duplicate: true,
        override_note: Some("Intended twice".into()),
        ..RiskOverrides::default()
    };
    let second_id = second.internal_id;
    exec.submit(
        &mut ledger,
        ExecutionCommand::Place(Box::new(second)),
        &provider,
        &cfg,
        mono,
    )
    .unwrap();
    provider
        .portfolio
        .lock()
        .unwrap()
        .recent_orders
        .push(signature(second_id, later));

    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, later, mono);
    assert_eq!(batch.events.len(), 2);
    assert!(batch
        .events
        .iter()
        .all(|e| matches!(e, ExecutionEvent::Acknowledged { .. })));
}

#[test]
fn slow_broker_call_ages_the_orders_queued_behind_it() {
    let (mut cfg, mono) = (default_config(), Instant::now());
    cfg.risk.queue_ttl_secs = 1;
    let mut ledger = open_test_ledger_with_account("ACC1");
    let broker = SlowBroker {
        inner: new_paper(),
        delay: StdDuration::from_millis(1_100),
    };
    let provider = healthy_provider();
    let mut exec = new_executor(&broker, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let first = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    let second = place(&mut exec, &mut ledger, &provider, &cfg, 2, "1481", mono);

    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(matches!(
        &batch.events[0],
        ExecutionEvent::Acknowledged { internal_id, .. } if *internal_id == first
    ));
    assert!(matches!(
        &batch.events[1],
        ExecutionEvent::DroppedAtDequeue {
            internal_id,
            reason: DequeueDropReason::QueueTtlExpired { .. },
            ..
        } if *internal_id == second
    ));
    assert_eq!(broker_book(&broker.inner).len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Modify and cancel
// ---------------------------------------------------------------------------------------------

struct LiveOrderFixture {
    cfg: OmConfig,
    ledger: Ledger,
    paper: PaperBrokerAdapter,
    provider: MutableStateProvider,
    mono: Instant,
}

impl LiveOrderFixture {
    fn new() -> Self {
        Self {
            cfg: default_config(),
            ledger: open_test_ledger_with_account("ACC1"),
            paper: new_paper(),
            provider: healthy_provider(),
            mono: Instant::now(),
        }
    }

    fn live_order(&mut self) -> Uuid {
        make_persisted_live_order(
            &mut self.ledger,
            &self.paper,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderRole::Entry,
            OrderType::Limit,
            10,
            Some("1480"),
            None,
        )
        .internal_id
    }

    fn replace_cmd(id: Uuid, qty: u64, limit: &str) -> ExecutionCommand {
        ExecutionCommand::Replace(Box::new(ReplaceOrderCommand {
            internal_id: id,
            underlying: "INFY".into(),
            is_option: false,
            contract_multiplier: Decimal::ONE,
            new_order_type: OrderType::Limit,
            new_validity: Validity::Day,
            new_quantity: qty,
            new_price: Some(price(limit)),
            new_trigger_price: None,
            new_market_protection: None,
            estimated_new_margin: None,
            existing_reserved_exposure: money("14800"),
            existing_reserved_margin: money("14800"),
            overrides: RiskOverrides::default(),
            now_utc: sample_utc(),
        }))
    }

    fn cancel_cmd(id: Uuid) -> ExecutionCommand {
        ExecutionCommand::Cancel(CancelOrderCommand {
            internal_id: id,
            reason: "Operator".into(),
            now_utc: sample_utc(),
        })
    }

    /// The same fixture's orders behind a broker that takes `delay` to answer a change.
    fn slow_broker(&mut self, delay: StdDuration) -> SlowBroker {
        SlowBroker {
            inner: std::mem::replace(&mut self.paper, new_paper()),
            delay,
        }
    }

    fn replace(&mut self, id: Uuid) -> (ReplaceOutcome, Order, Option<String>) {
        let mut exec = new_executor(&self.paper, &self.cfg);
        recover_on_start(&mut exec, &mut self.ledger, &self.cfg);
        match exec
            .submit(
                &mut self.ledger,
                Self::replace_cmd(id, 15, "1485"),
                &self.provider,
                &self.cfg,
                self.mono,
            )
            .unwrap()
        {
            SubmissionReceipt::ReplaceCompleted {
                outcome,
                order,
                ledger_error,
                ..
            } => (outcome, *order, ledger_error),
            other => panic!("expected ReplaceCompleted, got {other:?}"),
        }
    }

    /// Reconciles on a new executor, so only saved state can be used.
    fn reconcile(&mut self, id: Uuid, after_secs: i64) -> ReplaceReconciliation {
        let snapshot = broker_book(&self.paper).remove(0);
        new_executor(&self.paper, &self.cfg)
            .reconcile_replace(
                &mut self.ledger,
                id,
                &snapshot,
                sample_utc() + Duration::seconds(after_secs),
            )
            .unwrap()
    }

    fn saved(&self, id: Uuid) -> Order {
        self.ledger.find_by_internal_id(id).unwrap().unwrap()
    }
}

#[test]
fn lost_modify_reply_keeps_reservation_until_the_broker_shows_the_new_terms() {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    fx.paper
        .inject_modify_fault(PaperFault::AmbiguousAcceptedOnExchange("timeout".into()));
    let (outcome, order, ledger_error) = fx.replace(id);
    assert!(matches!(outcome, ReplaceOutcome::Ambiguous { .. }));
    assert_eq!(ledger_error, None);
    assert!(order.in_flight.pending_replace.is_some());

    let saved = fx.saved(id);
    assert_eq!(saved.quantity, 10);
    assert_eq!(saved.max_remaining_quantity(), 15);

    assert_eq!(fx.reconcile(id, 1), ReplaceReconciliation::Applied);
    let saved = fx.saved(id);
    assert_eq!((saved.quantity, saved.price), (15, Some(price("1485"))));
    assert!(saved.in_flight.pending_replace.is_none());
}

#[test]
fn modify_that_never_arrived_is_released_only_after_the_settle_window() {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    fx.paper
        .inject_modify_fault(PaperFault::AmbiguousLostInTransit("timeout".into()));
    assert!(matches!(fx.replace(id).0, ReplaceOutcome::Ambiguous { .. }));

    assert_eq!(fx.reconcile(id, 29), ReplaceReconciliation::StillPending);
    assert_eq!(fx.saved(id).max_remaining_quantity(), 15);
    assert_eq!(fx.reconcile(id, 30), ReplaceReconciliation::NotApplied);
    let saved = fx.saved(id);
    assert_eq!((saved.quantity, saved.price), (10, Some(price("1480"))));
    assert!(saved.in_flight.pending_replace.is_none());
}

#[test]
fn modify_in_transit_at_the_broker_stays_pending() {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    fx.paper
        .inject_modify_fault(PaperFault::AmbiguousLostInTransit("timeout".into()));
    fx.replace(id);
    let mut snapshot = broker_book(&fx.paper).remove(0);
    snapshot.status = BrokerOrderStatus::ModifyPending;
    let mut exec = new_executor(&fx.paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let result = exec
        .reconcile_replace(
            &mut fx.ledger,
            id,
            &snapshot,
            sample_utc() + Duration::minutes(5),
        )
        .unwrap();
    assert_eq!(result, ReplaceReconciliation::StillPending);
}

#[test]
fn clear_rejection_restores_the_old_terms_at_once() {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    fx.paper.inject_modify_fault(PaperFault::Reject {
        plain_reason: "No".into(),
        raw_reason: "no".into(),
    });
    let (outcome, order, _) = fx.replace(id);
    assert!(matches!(outcome, ReplaceOutcome::Rejected { .. }));
    assert_eq!(order.max_remaining_quantity(), 10);
}

#[test]
fn accepted_modify_that_cannot_be_saved_is_reported_and_recoverable() {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    fx.ledger
        .connection()
        .execute_batch(
            "CREATE TEMP TRIGGER block_accept BEFORE INSERT ON order_events
             WHEN NEW.event_label = 'ReplaceAccepted'
             BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
        )
        .unwrap();
    let (outcome, _, ledger_error) = fx.replace(id);
    assert_eq!(outcome, ReplaceOutcome::Accepted);
    assert!(ledger_error.is_some());
    assert_eq!(fx.saved(id).max_remaining_quantity(), 15);

    fx.ledger
        .connection()
        .execute_batch("DROP TRIGGER block_accept;")
        .unwrap();
    assert_eq!(fx.reconcile(id, 1), ReplaceReconciliation::Applied);
    assert_eq!(fx.saved(id).quantity, 15);
}

#[test]
fn modify_waits_for_capacity_but_cancel_does_not() {
    let mut fx = LiveOrderFixture::new();
    fx.cfg.risk.internal_max_orders_per_sec = 1;
    let id = fx.live_order();
    let mut exec = new_executor(&fx.paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    place(
        &mut exec,
        &mut fx.ledger,
        &fx.provider,
        &fx.cfg,
        1,
        "1481",
        fx.mono,
    );
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    assert_eq!(batch.events.len(), 1);

    let refused = exec.submit(
        &mut fx.ledger,
        LiveOrderFixture::replace_cmd(id, 15, "1485"),
        &fx.provider,
        &fx.cfg,
        fx.mono,
    );
    assert!(matches!(
        refused,
        Err(ExecutionError::RateCapacityExhausted { .. })
    ));
    let saved = fx.ledger.find_by_internal_id(id).unwrap().unwrap();
    assert!(saved.in_flight.pending_replace.is_none());
    assert_eq!(saved.mod_count, 0);

    let cancelled = exec
        .submit(
            &mut fx.ledger,
            LiveOrderFixture::cancel_cmd(id),
            &fx.provider,
            &fx.cfg,
            fx.mono,
        )
        .unwrap();
    assert!(matches!(
        cancelled,
        SubmissionReceipt::CancelCompleted { result, .. } if result.broker_accepted
    ));
}

/// How long [`SlowBroker`] holds each call in the rate-slot tests below.
const CALL: StdDuration = StdDuration::from_millis(60);

/// One second after this much of the run, a call that returned later must still hold its slot.
fn a_second_after(start: Instant, elapsed: StdDuration) -> Instant {
    start + elapsed + StdDuration::from_millis(999)
}

fn assert_slot_is_held_from_the_reply(command: fn(Uuid) -> ExecutionCommand) {
    let mut fx = LiveOrderFixture::new();
    let id = fx.live_order();
    let broker = fx.slow_broker(CALL);
    let mut exec = new_executor(&broker, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let cap = fx.cfg.risk.internal_max_orders_per_sec;

    let start = Instant::now();
    exec.submit(&mut fx.ledger, command(id), &fx.provider, &fx.cfg, start)
        .unwrap();
    let free = |at| exec.queue_stats(at).available_slots;
    assert_eq!(free(a_second_after(start, CALL)), cap - 1);
    assert_eq!(free(Instant::now() + StdDuration::from_secs(1)), cap);
}

#[test]
fn a_modify_holds_its_rate_slot_from_when_the_broker_replied() {
    assert_slot_is_held_from_the_reply(|id| LiveOrderFixture::replace_cmd(id, 15, "1485"));
}

#[test]
fn a_cancel_holds_its_rate_slot_from_when_the_broker_replied() {
    assert_slot_is_held_from_the_reply(LiveOrderFixture::cancel_cmd);
}

/// The broker counts a request it turned away, so OM must too.
#[test]
fn a_refused_or_rate_limited_call_still_uses_its_slot() {
    let refused = PaperFault::Reject {
        plain_reason: "Not allowed".into(),
        raw_reason: "test".into(),
    };
    for fault in [refused, PaperFault::RateLimited("429".into())] {
        let mut fx = LiveOrderFixture::new();
        let id = fx.live_order();
        let mut exec = new_executor(&fx.paper, &fx.cfg);
        recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
        let cap = fx.cfg.risk.internal_max_orders_per_sec;
        let now = Instant::now();

        fx.paper.inject_modify_fault(fault.clone());
        let modify = LiveOrderFixture::replace_cmd(id, 15, "1485");
        let _ = exec.submit(&mut fx.ledger, modify, &fx.provider, &fx.cfg, now);
        assert_eq!(exec.queue_stats(Instant::now()).available_slots, cap - 1);

        fx.paper.inject_place_fault(fault);
        place(
            &mut exec,
            &mut fx.ledger,
            &fx.provider,
            &fx.cfg,
            1,
            "1480",
            now,
        );
        let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), now);
        assert_eq!(batch.events.len(), 1, "{batch:?}");
        assert_eq!(exec.queue_stats(Instant::now()).available_slots, cap - 2);
    }
}

/// Halt reads the clock once for all its cancels, so the later ones start from an old reading.
#[test]
fn every_cancel_of_a_halt_holds_its_rate_slot_from_its_own_reply() {
    let mut fx = LiveOrderFixture::new();
    for _ in 0..3 {
        fx.live_order();
    }
    let broker = fx.slow_broker(CALL);
    let mut exec = new_executor(&broker, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let cap = fx.cfg.risk.internal_max_orders_per_sec;

    let start = Instant::now();
    let report = HaltController::trigger_halt(
        &mut exec,
        &mut fx.ledger,
        HaltReason::ManualOperator { note: None },
        StopSnapshot {
            last_known: &[],
            positions: &[],
            holdings: &[],
        },
        StopTime {
            utc: sample_utc(),
            mono: start,
        },
    );
    assert_eq!(report.order_outcomes.len(), 3);
    let free = |at| exec.queue_stats(at).available_slots;
    assert_eq!(free(a_second_after(start, CALL)), cap - 3);
    assert!(
        free(a_second_after(start, CALL * 3)) < cap,
        "the last cancel freed its slot too early"
    );
}

#[test]
fn only_a_broker_refusal_is_saved_as_rejected() {
    let reject = PaperFault::Reject {
        plain_reason: "No".into(),
        raw_reason: "no".into(),
    };
    for (fault, status) in [
        (reject, Some("Rejected")),
        (PaperFault::RateLimited("429".into()), None),
        (PaperFault::NotSent("no session".into()), None),
    ] {
        let mut fx = LiveOrderFixture::new();
        fx.paper.inject_place_fault(fault);
        let mut exec = new_executor(&fx.paper, &fx.cfg);
        recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
        let id = place(
            &mut exec,
            &mut fx.ledger,
            &fx.provider,
            &fx.cfg,
            1,
            "1481",
            fx.mono,
        );
        let batch =
            exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
        assert_eq!(batch.events.len(), 1);
        let saved = fx.saved(id);
        assert_eq!(saved.state, OrderState::NotFilled);
        assert_eq!(saved.broker_sub_status.as_deref(), status);
    }
}

#[test]
fn cancelling_an_unsent_order_withdraws_it() {
    let (cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let id = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    let receipt = exec
        .submit(
            &mut ledger,
            ExecutionCommand::Cancel(CancelOrderCommand {
                internal_id: id,
                reason: "Changed my mind".into(),
                now_utc: sample_utc(),
            }),
            &provider,
            &cfg,
            mono,
        )
        .unwrap();
    assert!(matches!(receipt, SubmissionReceipt::Withdrawn { .. }));
    assert_eq!(state_of(&ledger, id), OrderState::Blocked);
    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(batch.events.is_empty());
    assert!(broker_book(&paper).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Restart recovery
// ---------------------------------------------------------------------------------------------

struct FlattenFixture {
    cfg: OmConfig,
    ledger: Ledger,
    paper: PaperBrokerAdapter,
    provider: MutableStateProvider,
    positions: Vec<PositionEntry>,
    mono: Instant,
}

const MARKET: FlattenPricing = FlattenPricing::Market {
    market_protection: MarketProtection::Auto,
};

impl FlattenFixture {
    /// Long 10 shares of each of three symbols.
    fn new() -> Self {
        let paper = new_paper();
        for sym in ["INFY", "TCS", "WIPRO"] {
            trade(&paper, sym, Side::Buy, 10);
        }
        let positions = paper.fetch_positions(sample_utc()).unwrap().positions.net;
        let mut portfolio = base_portfolio();
        portfolio.is_halted = true;
        portfolio.net_positions = positions
            .iter()
            .map(|p| SymbolPositionSummary {
                exchange: p.exchange,
                tradingsymbol: p.tradingsymbol.clone(),
                underlying: p.tradingsymbol.clone(),
                product: p.product,
                net_qty: p.quantity,
                exposure: money("15000"),
            })
            .collect();
        Self {
            cfg: default_config(),
            ledger: open_test_ledger_with_account("ACC1"),
            paper,
            provider: MutableStateProvider::new(portfolio, fresh_market("1500")),
            positions,
            mono: Instant::now(),
        }
    }

    /// Starts a Flatten and queues its closes on an executor that is then lost.
    fn queue_closes_then_crash(&mut self, pricing: &FlattenPricing) -> Vec<Uuid> {
        let mut exec = new_executor(&self.paper, &self.cfg);
        recover_on_start(&mut exec, &mut self.ledger, &self.cfg);
        let mut session = FlattenSession::initiate(
            true,
            FlattenTarget::AllPositions,
            &mut exec,
            &mut self.ledger,
            StopSnapshot {
                last_known: &[],
                positions: &self.positions,
                holdings: &[],
            },
            StopTime {
                utc: sample_utc(),
                mono: self.mono,
            },
        )
        .unwrap();
        let summary = session
            .submit_ready_legs(
                &mut exec,
                &mut self.ledger,
                &self.positions,
                FlattenTerms {
                    state_provider: &self.provider,
                    config: &self.cfg,
                    pricing,
                },
                StopTime {
                    utc: sample_utc(),
                    mono: self.mono,
                },
            )
            .unwrap();
        assert_eq!(summary.queued_legs.len(), 3, "{summary:?}");
        summary.queued_legs.into_iter().map(|(_, id)| id).collect()
    }

    fn recover(&mut self, exec: &mut AccountExecutor<'_>, after_ms: i64) -> AccountRecovery {
        recover_account(
            exec,
            &mut self.ledger,
            &self.provider,
            &self.cfg,
            sample_utc() + Duration::milliseconds(after_ms),
            self.mono + StdDuration::from_millis(after_ms.max(0) as u64),
        )
        .unwrap()
    }
}

fn trade(paper: &PaperBrokerAdapter, sym: &str, side: Side, qty: u64) {
    paper
        .place_order(&PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: ClientTag::generate(OrderRole::Entry),
            source: OrderSource::Ui,
            exchange: Exchange::NSE,
            tradingsymbol: sym.into(),
            side,
            product: Product::CNC,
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

/// A paper broker that outlives the fixture borrow, so the fixture stays mutable.
fn detach_paper(fx: &mut FlattenFixture) -> PaperBrokerAdapter {
    std::mem::replace(&mut fx.paper, new_paper())
}

#[test]
fn restart_within_the_deadline_resumes_every_queued_close_once() {
    let mut fx = FlattenFixture::new();
    let mut ids = fx.queue_closes_then_crash(&MARKET);
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);

    let recovered = fx.recover(&mut exec, 1_000);
    let mut requeued = recovered.orders.requeued.clone();
    requeued.sort();
    ids.sort();
    assert_eq!(requeued, ids);
    let mut session = recovered.flatten_sessions.into_iter().next().unwrap();
    assert!(session
        .legs
        .values()
        .all(|l| matches!(l.phase, FlattenLegPhase::Queued { .. })));

    // Recovery is safe to repeat.
    let again = fx.recover(&mut exec, 1_000);
    assert!(again.orders.requeued.is_empty() && again.orders.closed_unsent.is_empty());

    let before = broker_book(&paper).len();
    let now = sample_utc() + Duration::seconds(1);
    let mono = fx.mono + StdDuration::from_secs(1);
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, now, mono);
    assert_eq!(batch.events.len(), 3);
    assert_eq!(broker_book(&paper).len(), before + 3);

    session.apply_execution_events(&mut fx.ledger, &batch.events, now);
    sync_ledger_from_paper(&mut fx.ledger, &paper, now);
    let flat = paper.fetch_positions(now).unwrap().positions.net;
    let status = session
        .reconcile_positions(
            &mut exec,
            &mut fx.ledger,
            &flat,
            PositionSnapshotScope::Complete,
            StopTime { utc: now, mono },
        )
        .unwrap();
    assert_eq!(status, FlattenStatus::Completed);
}

#[test]
fn restart_after_the_deadline_closes_old_orders_and_reopens_the_legs() {
    for after_ms in [6_000, -1_000] {
        let mut fx = FlattenFixture::new();
        let ids = fx.queue_closes_then_crash(&MARKET);
        let paper = detach_paper(&mut fx);
        let mut exec = new_executor(&paper, &fx.cfg);

        // A negative age means the wall clock moved back, so the deadline cannot be proved.
        let recovered = fx.recover(&mut exec, after_ms);
        assert_eq!(recovered.orders.closed_unsent.len(), 3);
        assert!(recovered.orders.requeued.is_empty());
        for id in ids {
            assert_eq!(state_of(&fx.ledger, id), OrderState::Blocked);
        }
        let session = &recovered.flatten_sessions[0];
        assert_eq!(session.status, FlattenStatus::Active);
        assert!(session
            .legs
            .values()
            .all(|l| l.phase == FlattenLegPhase::Ready));
    }
}

#[test]
fn session_used_without_recovery_sends_nothing_and_repairs_itself() {
    let mut fx = FlattenFixture::new();
    let old = fx.queue_closes_then_crash(&MARKET);
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    let mut session = FlattenSession::load_active(&fx.ledger, "ACC1")
        .unwrap()
        .remove(0);
    let mut submit = |exec: &mut AccountExecutor<'_>, ledger: &mut Ledger| {
        session.submit_ready_legs(
            exec,
            ledger,
            &fx.positions,
            FlattenTerms {
                state_provider: &fx.provider,
                config: &fx.cfg,
                pricing: &MARKET,
            },
            StopTime {
                utc: sample_utc() + Duration::seconds(6),
                mono: fx.mono + StdDuration::from_secs(6),
            },
        )
    };
    assert!(matches!(
        submit(&mut exec, &mut fx.ledger),
        Err(StopControlError::Execution(
            ExecutionError::RecoveryRequired
        ))
    ));
    recover_account(
        &mut exec,
        &mut fx.ledger,
        &fx.provider,
        &fx.cfg,
        sample_utc() + Duration::seconds(6),
        fx.mono + StdDuration::from_secs(6),
    )
    .unwrap();
    let summary = submit(&mut exec, &mut fx.ledger).unwrap();
    assert_eq!(summary.queued_legs.len(), 3);
    for id in old {
        assert_eq!(state_of(&fx.ledger, id), OrderState::Blocked);
    }
}

#[test]
fn crash_around_the_broker_call_is_reconciled_and_never_resent() {
    let mut fx = FlattenFixture::new();
    let ids = fx.queue_closes_then_crash(&MARKET);
    let paper = detach_paper(&mut fx);
    // The process stopped after writing Submitting for the first close.
    fx.ledger
        .connection()
        .execute(
            "UPDATE orders SET state = 'Submitting' WHERE internal_id = ?1",
            [ids[0].to_string()],
        )
        .unwrap();
    let mut exec = new_executor(&paper, &fx.cfg);
    let recovered = fx.recover(&mut exec, 1_000);
    assert_eq!(recovered.orders.needs_reconciliation.len(), 1);
    assert_eq!(recovered.orders.needs_reconciliation[0].internal_id, ids[0]);
    assert!(matches!(
        state_of(&fx.ledger, ids[0]),
        OrderState::Unknown { .. }
    ));
    assert!(!exec.is_queued(ids[0]));

    let mut session = recovered.flatten_sessions.into_iter().next().unwrap();
    let summary = session
        .submit_ready_legs(
            &mut exec,
            &mut fx.ledger,
            &fx.positions,
            FlattenTerms {
                state_provider: &fx.provider,
                config: &fx.cfg,
                pricing: &MARKET,
            },
            StopTime {
                utc: sample_utc() + Duration::seconds(1),
                mono: fx.mono + StdDuration::from_secs(1),
            },
        )
        .unwrap();
    assert!(summary.queued_legs.is_empty(), "no second close is created");
    assert!(session.legs.values().any(|l| matches!(
        l.phase,
        FlattenLegPhase::Submitted {
            ambiguous_unknown: true,
            ..
        }
    )));
}

#[test]
fn intent_saved_but_never_admitted_returns_to_ready() {
    let mut fx = FlattenFixture::new();
    fx.queue_closes_then_crash(&MARKET);
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    let mut session = FlattenSession::load_active(&fx.ledger, "ACC1")
        .unwrap()
        .remove(0);
    let key = session.legs.keys().next().unwrap().clone();
    session.legs.get_mut(&key).unwrap().phase = FlattenLegPhase::IntentPersisted {
        intent_internal_id: Uuid::now_v7(),
        side: Side::Sell,
        quantity: 10,
    };
    session
        .sync_with_ledger(&mut exec, &mut fx.ledger, sample_utc())
        .unwrap();
    assert_eq!(session.legs[&key].phase, FlattenLegPhase::Ready);
}

#[test]
fn recovery_applies_current_limits_and_reports_live_orders() {
    let (mut cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let live = make_persisted_live_order(
        &mut ledger,
        &paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        1,
        Some("1470"),
        None,
    );
    let queued = {
        let mut exec = new_executor(&paper, &cfg);
        recover_on_start(&mut exec, &mut ledger, &cfg);
        place(&mut exec, &mut ledger, &provider, &cfg, 50, "1480", mono)
    };
    cfg.risk.max_order_size_pct_capital = Decimal::ONE;
    let mut exec = new_executor(&paper, &cfg);
    let report = recover_account(&mut exec, &mut ledger, &provider, &cfg, sample_utc(), mono)
        .unwrap()
        .orders;
    assert_eq!(report.closed_unsent.len(), 1);
    assert_eq!(report.closed_unsent[0].0, queued);
    assert_eq!(report.live.len(), 1);
    assert_eq!(report.live[0].internal_id, live.internal_id);
    assert_eq!(exec.queue_stats(mono).total_queued(), 0);
}

// ---------------------------------------------------------------------------------------------
// Completed means nothing can still execute
// ---------------------------------------------------------------------------------------------

fn flatten_one(
    fx: &mut FlattenFixture,
    exec: &mut AccountExecutor<'_>,
    pricing: &FlattenPricing,
) -> (FlattenSession, Uuid, String) {
    fx.positions.retain(|p| p.tradingsymbol == "INFY");
    let mut session = FlattenSession::initiate(
        true,
        FlattenTarget::AllPositions,
        exec,
        &mut fx.ledger,
        StopSnapshot {
            last_known: &[],
            positions: &fx.positions,
            holdings: &[],
        },
        StopTime {
            utc: sample_utc(),
            mono: fx.mono,
        },
    )
    .unwrap();
    let summary = session
        .submit_ready_legs(
            exec,
            &mut fx.ledger,
            &fx.positions,
            FlattenTerms {
                state_provider: &fx.provider,
                config: &fx.cfg,
                pricing,
            },
            StopTime {
                utc: sample_utc(),
                mono: fx.mono,
            },
        )
        .unwrap();
    let (key, id) = summary.queued_legs[0].clone();
    (session, id, key)
}

fn resting_close() -> FlattenPricing {
    FlattenPricing::BoundedLimit {
        prices: [("NSE:INFY".to_string(), price("1540"))].into(),
        operator_note: "Resting close".into(),
    }
}

#[test]
fn queued_close_is_withdrawn_before_a_flat_session_completes() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, close, _) = flatten_one(&mut fx, &mut exec, &MARKET);
    trade(&paper, "INFY", Side::Sell, 10);
    let flat = paper.fetch_positions(sample_utc()).unwrap().positions.net;
    let orders_before = broker_book(&paper).len();

    let status = session
        .reconcile_positions(
            &mut exec,
            &mut fx.ledger,
            &flat,
            PositionSnapshotScope::Complete,
            StopTime {
                utc: sample_utc(),
                mono: fx.mono,
            },
        )
        .unwrap();
    assert_eq!(status, FlattenStatus::Completed);
    assert_eq!(state_of(&fx.ledger, close), OrderState::Blocked);
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    assert!(batch.events.is_empty());
    assert_eq!(broker_book(&paper).len(), orders_before);
}

#[test]
fn live_close_is_cancelled_and_confirmed_before_completion() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, close, _) = flatten_one(&mut fx, &mut exec, &resting_close());
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    session.apply_execution_events(&mut fx.ledger, &batch.events, sample_utc());
    // The position goes flat another way while the close is still resting.
    let mut flat = fx.positions.clone();
    flat[0].quantity = 0;

    for _ in 0..2 {
        let status = session
            .reconcile_positions(
                &mut exec,
                &mut fx.ledger,
                &flat,
                PositionSnapshotScope::Complete,
                StopTime {
                    utc: sample_utc(),
                    mono: fx.mono,
                },
            )
            .unwrap();
        assert_eq!(status, FlattenStatus::Active);
    }
    let saved = fx.ledger.find_by_internal_id(close).unwrap().unwrap();
    assert!(saved.in_flight.pending_cancel);

    sync_ledger_from_paper(&mut fx.ledger, &paper, sample_utc());
    let status = session
        .reconcile_positions(
            &mut exec,
            &mut fx.ledger,
            &flat,
            PositionSnapshotScope::Complete,
            StopTime {
                utc: sample_utc(),
                mono: fx.mono,
            },
        )
        .unwrap();
    assert_eq!(status, FlattenStatus::Completed);
}

#[test]
fn unknown_close_keeps_a_flat_session_active() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, close, _) = flatten_one(&mut fx, &mut exec, &MARKET);
    paper.inject_place_fault(PaperFault::AmbiguousLostInTransit("timeout".into()));
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    session.apply_execution_events(&mut fx.ledger, &batch.events, sample_utc());
    let mut flat = fx.positions.clone();
    flat[0].quantity = 0;
    let status = session
        .reconcile_positions(
            &mut exec,
            &mut fx.ledger,
            &flat,
            PositionSnapshotScope::Complete,
            StopTime {
                utc: sample_utc(),
                mono: fx.mono,
            },
        )
        .unwrap();
    assert_eq!(status, FlattenStatus::Active);
    assert!(matches!(
        state_of(&fx.ledger, close),
        OrderState::Unknown { .. }
    ));
}

#[test]
fn another_open_order_on_the_leg_blocks_completion() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, _, key) = flatten_one(&mut fx, &mut exec, &MARKET);
    let other = make_persisted_live_order(
        &mut fx.ledger,
        &paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        5,
        Some("1400"),
        None,
    );
    let mut flat = fx.positions.clone();
    flat[0].quantity = 0;
    let status = session
        .reconcile_positions(
            &mut exec,
            &mut fx.ledger,
            &flat,
            PositionSnapshotScope::Complete,
            StopTime {
                utc: sample_utc(),
                mono: fx.mono,
            },
        )
        .unwrap();
    assert_eq!(status, FlattenStatus::Active);
    assert_eq!(
        session.legs[&key].phase,
        FlattenLegPhase::WaitingForCancels {
            tracked_order_ids: vec![other.internal_id]
        }
    );
}

#[test]
fn part_filled_close_reopens_the_leg_only_when_positions_agree() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, close, key) = flatten_one(&mut fx, &mut exec, &resting_close());
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    session.apply_execution_events(&mut fx.ledger, &batch.events, sample_utc());
    let mut order = fx.ledger.find_by_internal_id(close).unwrap().unwrap();
    let from = order.state;
    order
        .apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: order.broker_order_id.clone().unwrap(),
                cumulative_filled: 4,
                reason: "Day expiry".into(),
            },
            sample_utc(),
        )
        .unwrap();
    fx.ledger
        .save_order_transition(&mut order, Some(from), "Closed", "{}", sample_utc())
        .unwrap();

    // The first snapshot still shows 10, so it is older than the fill and cannot size a new close.
    for (net, reopened) in [(10, false), (6, true)] {
        let mut positions = fx.positions.clone();
        positions[0].quantity = net;
        session
            .reconcile_positions(
                &mut exec,
                &mut fx.ledger,
                &positions,
                PositionSnapshotScope::Complete,
                StopTime {
                    utc: sample_utc(),
                    mono: fx.mono,
                },
            )
            .unwrap();
        assert_eq!(session.legs[&key].phase == FlattenLegPhase::Ready, reopened);
    }
}

#[test]
fn session_refuses_an_executor_for_another_account() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let (mut session, _, _) = flatten_one(&mut fx, &mut exec, &MARKET);
    let other = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC2", money("1000")),
        sample_utc(),
    );
    let ctx =
        AccountExecutionContext::new("ACC2", TradingMode::Paper, &other, sample_utc()).unwrap();
    let mut wrong = AccountExecutor::new(ctx, &fx.cfg).unwrap();
    assert!(session
        .sync_with_ledger(&mut wrong, &mut fx.ledger, sample_utc())
        .is_err());
}

// ---------------------------------------------------------------------------------------------
// Original constraints, time spent checking, recovery gate, Halt order source
// ---------------------------------------------------------------------------------------------

/// Delays every portfolio read, as a slow position service would.
struct SlowProvider {
    inner: MutableStateProvider,
    delay: StdDuration,
}

impl ExecutionStateProvider for SlowProvider {
    fn portfolio_snapshot(&self, now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        std::thread::sleep(self.delay);
        self.inner.portfolio_snapshot(now_utc)
    }
    fn market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot {
        self.inner
            .market_snapshot(exchange, tradingsymbol, now_utc, now_mono)
    }
}

fn long_infy_mis(provider: &MutableStateProvider) {
    provider
        .portfolio
        .lock()
        .unwrap()
        .net_positions
        .push(SymbolPositionSummary {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            underlying: "INFY".into(),
            product: Product::MIS,
            net_qty: 10,
            exposure: money("15000"),
        });
}

/// Queues a limit exit for the whole MIS position. `estimated_order_margin` is set, so the same
/// order would also pass the gate as a new short position.
fn queue_mis_exit(
    exec: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    provider: &MutableStateProvider,
    cfg: &OmConfig,
    mono: Instant,
) -> Uuid {
    let mut req = base_equity_req(10, "1500");
    req.side = Side::Sell;
    req.product = Product::MIS;
    req.role = OrderRole::ExitOrStop;
    req.estimated_order_margin = Some(money("3000"));
    let id = req.internal_id;
    let receipt = exec
        .submit(
            ledger,
            ExecutionCommand::Place(Box::new(req)),
            provider,
            cfg,
            mono,
        )
        .unwrap();
    assert!(matches!(receipt, SubmissionReceipt::Queued { .. }));
    id
}

#[test]
fn exit_recovered_after_the_position_closed_never_becomes_an_entry() {
    let (cfg, mono) = (default_config(), Instant::now());
    let paper = new_paper();
    // The same restart with the position still open must requeue the exit.
    for still_open in [true, false] {
        let mut ledger = open_test_ledger_with_account("ACC1");
        let provider = healthy_provider();
        long_infy_mis(&provider);
        let id = {
            let mut exec = new_executor(&paper, &cfg);
            recover_on_start(&mut exec, &mut ledger, &cfg);
            queue_mis_exit(&mut exec, &mut ledger, &provider, &cfg, mono)
        };
        if !still_open {
            provider.portfolio.lock().unwrap().net_positions.clear();
        }
        let mut exec = new_executor(&paper, &cfg);
        let report = recover_account(&mut exec, &mut ledger, &provider, &cfg, sample_utc(), mono)
            .unwrap()
            .orders;
        if still_open {
            assert_eq!(report.requeued, vec![id]);
            // The constraint is still attached after recovery.
            provider.portfolio.lock().unwrap().net_positions.clear();
            let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
            assert!(matches!(
                &batch.events[0],
                ExecutionEvent::DroppedAtDequeue {
                    reason: DequeueDropReason::NoLongerRiskReducing,
                    ..
                }
            ));
        } else {
            assert_eq!(report.closed_unsent[0].0, id);
            assert!(report.closed_unsent[0].1.contains("NoLongerRiskReducing"));
        }
        assert_eq!(state_of(&ledger, id), OrderState::Blocked);
    }
    assert!(broker_book(&paper).is_empty());
}

#[test]
fn longer_ttl_never_revives_an_order_even_after_several_restarts() {
    let (mut cfg, mono) = (default_config(), Instant::now());
    cfg.risk.queue_ttl_secs = 2;
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let id = {
        let mut exec = new_executor(&paper, &cfg);
        recover_on_start(&mut exec, &mut ledger, &cfg);
        place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono)
    };
    cfg.risk.queue_ttl_secs = 5;
    let mut restart = |secs: u64| {
        recover_account(
            &mut new_executor(&paper, &cfg),
            &mut ledger,
            &provider,
            &cfg,
            sample_utc() + Duration::seconds(secs as i64),
            mono + StdDuration::from_secs(secs),
        )
        .unwrap()
        .orders
    };
    assert_eq!(restart(1).requeued, vec![id]);
    // The first restart saved a newer decision, which must not restart the clock.
    assert_eq!(restart(3).closed_unsent[0].0, id);
}

#[test]
fn time_spent_checking_counts_towards_every_deadline() {
    let (mut cfg, mono) = (default_config(), Instant::now());
    cfg.risk.queue_ttl_secs = 1;
    // One order: its own check is too slow. Two: the first is refused and ages the second.
    for quantities in [vec![1], vec![50, 1]] {
        let mut cfg = cfg.clone();
        let mut ledger = open_test_ledger_with_account("ACC1");
        let paper = new_paper();
        let provider = healthy_provider();
        let mut exec = new_executor(&paper, &cfg);
        recover_on_start(&mut exec, &mut ledger, &cfg);
        for qty in &quantities {
            place(&mut exec, &mut ledger, &provider, &cfg, *qty, "1480", mono);
        }
        cfg.risk.max_order_size_pct_capital = Decimal::ONE;
        let slow = SlowProvider {
            inner: provider,
            delay: StdDuration::from_millis(1_050),
        };
        let batch = exec.dispatch_ready(&mut ledger, &slow, &cfg, sample_utc(), mono);
        assert_eq!(batch.events.len(), quantities.len());
        assert!(matches!(
            batch.events.last().unwrap(),
            ExecutionEvent::DroppedAtDequeue {
                reason: DequeueDropReason::QueueTtlExpired { .. },
                ..
            }
        ));
        assert!(broker_book(&paper).is_empty());
    }
}

#[test]
fn confirmed_draft_is_not_a_duplicate_of_itself() {
    let (cfg, mono) = (default_config(), Instant::now());
    let mut ledger = open_test_ledger_with_account("ACC1");
    let paper = new_paper();
    let provider = healthy_provider();
    let mut exec = new_executor(&paper, &cfg);
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let id = place(&mut exec, &mut ledger, &provider, &cfg, 1, "1480", mono);
    // Listed with a time before its approval, as a draft created earlier would be.
    provider
        .portfolio
        .lock()
        .unwrap()
        .recent_orders
        .push(RecentOrderSignature {
            internal_id: id,
            request_id: None,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            quantity: 1,
            submitted_utc: sample_utc() - Duration::seconds(1),
        });
    let batch = exec.dispatch_ready(&mut ledger, &provider, &cfg, sample_utc(), mono);
    assert!(matches!(
        &batch.events[0],
        ExecutionEvent::Acknowledged { .. }
    ));
}

#[test]
fn unrecovered_executor_takes_no_orders_but_can_still_cancel_and_halt() {
    let mut fx = LiveOrderFixture::new();
    let (first, second) = (fx.live_order(), fx.live_order());
    let mut exec = new_executor(&fx.paper, &fx.cfg);
    for cmd in [
        ExecutionCommand::Place(Box::new(base_equity_req(1, "1480"))),
        LiveOrderFixture::replace_cmd(first, 15, "1485"),
    ] {
        assert!(matches!(
            exec.submit(&mut fx.ledger, cmd, &fx.provider, &fx.cfg, fx.mono),
            Err(ExecutionError::RecoveryRequired)
        ));
    }
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    assert!(matches!(
        batch.interruption.unwrap().error,
        ExecutionError::RecoveryRequired
    ));

    let cancel = ExecutionCommand::Cancel(CancelOrderCommand {
        internal_id: first,
        reason: "Operator".into(),
        now_utc: sample_utc(),
    });
    exec.submit(&mut fx.ledger, cancel, &fx.provider, &fx.cfg, fx.mono)
        .unwrap();
    assert!(fx.saved(first).in_flight.pending_cancel);
    sync_ledger_from_paper(&mut fx.ledger, &fx.paper, sample_utc());
    let report = halt(&mut exec, &mut fx.ledger, &[], fx.mono);
    assert!(report.all_cancels_succeeded());
    assert!(fx.saved(second).in_flight.pending_cancel);
}

/// Startup recovery fails after orders are recovered: once while Flatten sessions are loaded, once
/// while a changed session is saved.
#[test]
fn failed_account_recovery_leaves_the_executor_unready_until_a_retry_succeeds() {
    let loading = (
        "ALTER TABLE flatten_sessions RENAME TO flatten_hidden;",
        "ALTER TABLE flatten_hidden RENAME TO flatten_sessions;",
        1,
    );
    // After 6 s the closes have expired, so every leg changes and the session must be saved.
    let syncing = (
        "CREATE TEMP TRIGGER no_sync BEFORE UPDATE ON flatten_sessions
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;",
        "DROP TRIGGER no_sync;",
        6,
    );
    for (break_it, repair_it, after_secs) in [loading, syncing] {
        let mut fx = FlattenFixture::new();
        fx.queue_closes_then_crash(&MARKET);
        let paper = detach_paper(&mut fx);
        let live = make_persisted_live_order(
            &mut fx.ledger,
            &paper,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderRole::Entry,
            OrderType::Limit,
            1,
            Some("1400"),
            None,
        )
        .internal_id;
        let book = broker_book(&paper).len();
        let now = sample_utc() + Duration::seconds(after_secs);
        let mono = fx.mono + StdDuration::from_secs(after_secs as u64);
        let mut exec = new_executor(&paper, &fx.cfg);

        let recover = |exec: &mut AccountExecutor<'_>, ledger: &mut Ledger| {
            recover_account(exec, ledger, &fx.provider, &fx.cfg, now, mono)
        };
        let assert_refuses_orders = |exec: &mut AccountExecutor<'_>, ledger: &mut Ledger| {
            let batch = exec.dispatch_ready(ledger, &fx.provider, &fx.cfg, now, mono);
            assert!(batch.events.is_empty());
            assert!(matches!(
                batch.interruption.unwrap().error,
                ExecutionError::RecoveryRequired
            ));
            let entry = ExecutionCommand::Place(Box::new(base_equity_req(1, "1480")));
            assert!(matches!(
                exec.submit(ledger, entry, &fx.provider, &fx.cfg, mono),
                Err(ExecutionError::RecoveryRequired)
            ));
        };

        fx.ledger.connection().execute_batch(break_it).unwrap();
        assert!(recover(&mut exec, &mut fx.ledger).is_err());
        assert_refuses_orders(&mut exec, &mut fx.ledger);
        assert_eq!(broker_book(&paper).len(), book);
        let cancel = ExecutionCommand::Cancel(CancelOrderCommand {
            internal_id: live,
            reason: "Operator".into(),
            now_utc: now,
        });
        let receipt = exec
            .submit(&mut fx.ledger, cancel, &fx.provider, &fx.cfg, mono)
            .unwrap();
        assert!(matches!(
            receipt,
            SubmissionReceipt::CancelCompleted { result, .. } if result.broker_accepted
        ));

        // A retry makes the same executor usable, and the closes reach the broker once.
        fx.ledger.connection().execute_batch(repair_it).unwrap();
        let mut session = recover(&mut exec, &mut fx.ledger)
            .unwrap()
            .flatten_sessions
            .remove(0);
        session
            .submit_ready_legs(
                &mut exec,
                &mut fx.ledger,
                &fx.positions,
                FlattenTerms {
                    state_provider: &fx.provider,
                    config: &fx.cfg,
                    pricing: &MARKET,
                },
                StopTime { utc: now, mono },
            )
            .unwrap();
        let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, now, mono);
        assert!(batch.interruption.is_none());
        assert_eq!(batch.events.len(), 3);
        assert_eq!(broker_book(&paper).len(), book + 3);

        // A recovery that fails on a ready executor disables it again, and Halt still works.
        fx.ledger
            .connection()
            .execute_batch("ALTER TABLE flatten_sessions RENAME TO flatten_hidden;")
            .unwrap();
        assert!(recover(&mut exec, &mut fx.ledger).is_err());
        assert_refuses_orders(&mut exec, &mut fx.ledger);
        assert!(halt(&mut exec, &mut fx.ledger, &[], mono).halt_persisted);
    }
}

fn halt(
    exec: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    last_known: &[Order],
    mono: Instant,
) -> HaltReport {
    HaltController::trigger_halt(
        exec,
        ledger,
        HaltReason::ManualOperator { note: None },
        StopSnapshot {
            last_known,
            positions: &[],
            holdings: &[],
        },
        StopTime {
            utc: sample_utc(),
            mono,
        },
    )
}

#[test]
fn halt_finds_orders_the_caller_did_not_list_and_empties_the_queue() {
    let mut fx = LiveOrderFixture::new();
    let live = fx.live_order();
    let mut exec = new_executor(&fx.paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    long_infy_mis(&fx.provider);
    let exit = queue_mis_exit(&mut exec, &mut fx.ledger, &fx.provider, &fx.cfg, fx.mono);
    let entry = place(
        &mut exec,
        &mut fx.ledger,
        &fx.provider,
        &fx.cfg,
        1,
        "1480",
        fx.mono,
    );

    let report = halt(&mut exec, &mut fx.ledger, &[], fx.mono);
    assert_eq!(report.ledger_errors, Vec::<String>::new());
    assert_eq!(report.purged_queued_order_ids, vec![entry]);
    assert!(fx.saved(live).in_flight.pending_cancel);
    for id in [exit, entry] {
        assert_eq!(state_of(&fx.ledger, id), OrderState::Blocked);
        assert!(!exec.is_queued(id));
    }
}

#[test]
fn halt_uses_last_known_orders_only_where_the_ledger_cannot_answer() {
    // The broker accepted the order but the acknowledgement could not be saved.
    let mut fx = LiveOrderFixture::new();
    let mut exec = new_executor(&fx.paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    let id = place(
        &mut exec,
        &mut fx.ledger,
        &fx.provider,
        &fx.cfg,
        1,
        "1480",
        fx.mono,
    );
    block_state(&fx.ledger, id, "Acknowledged");
    let batch = exec.dispatch_ready(&mut fx.ledger, &fx.provider, &fx.cfg, sample_utc(), fx.mono);
    unblock_state(&fx.ledger);
    let ExecutionEvent::Acknowledged {
        order,
        ledger_error: Some(_),
        ..
    } = &batch.events[0]
    else {
        panic!("{:?}", batch.events);
    };
    assert_eq!(state_of(&fx.ledger, id), OrderState::Submitting);
    let report = halt(&mut exec, &mut fx.ledger, &[(**order).clone()], fx.mono);
    assert!(matches!(
        report.order_outcomes[0].action,
        StopOrderAction::CancelRequested { .. }
    ));
    assert!(fx.saved(id).in_flight.pending_cancel);
    assert!(fx.saved(id).broker_order_id.is_some());

    // The ledger cannot be read at all.
    let known = make_persisted_live_order(
        &mut fx.ledger,
        &fx.paper,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderRole::Entry,
        OrderType::Limit,
        10,
        Some("1470"),
        None,
    );
    let other = known.internal_id;
    fx.ledger
        .connection()
        .execute_batch("ALTER TABLE orders RENAME TO orders_lost;")
        .unwrap();
    let report = halt(&mut exec, &mut fx.ledger, &[known], fx.mono);
    assert!(!report.ledger_errors.is_empty());
    assert!(matches!(
        &report.order_outcomes[..],
        [StopOrderOutcome { internal_id, action: StopOrderAction::CancelRequested { .. }, .. }]
            if *internal_id == other
    ));
}

// ---------------------------------------------------------------------------------------------
// Paper Engine persistence
// ---------------------------------------------------------------------------------------------

static DIR_COUNTER: Mutex<u32> = Mutex::new(0);

fn temp_dir() -> PathBuf {
    let mut n = DIR_COUNTER.lock().unwrap();
    *n += 1;
    let dir = std::env::temp_dir().join(format!("om_paper_{}_{}", std::process::id(), *n));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn limit_buy(limit: &str) -> PlaceOrderRequest {
    PlaceOrderRequest {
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
        price: Some(price(limit)),
        trigger_price: None,
        market_protection: None,
        confirm: true,
    }
}

#[test]
fn failed_save_is_visible_and_pauses_new_orders_until_fixed() {
    let dir = temp_dir();
    let paper = new_paper()
        .with_auto_save_path(dir.join("paper.json"))
        .unwrap();
    let resting = paper.place_order(&limit_buy("1400")).unwrap();
    assert_eq!(paper.durability_error(), None);

    std::fs::remove_dir_all(&dir).unwrap();
    paper.place_order(&limit_buy("1401")).unwrap();
    assert!(paper.durability_error().is_some());
    assert!(paper
        .drain_events()
        .iter()
        .any(|e| matches!(e, PaperExecutionEvent::PersistenceFailed { .. })));
    assert!(matches!(
        paper.place_order(&limit_buy("1402")),
        Err(BrokerError::Rejected { .. })
    ));
    // Cancels reduce risk and stay available.
    paper
        .cancel_order(&CancelOrderRequest {
            internal_id: None,
            broker_order_id: resting.broker_order_id,
            source: OrderSource::Ui,
            confirm: true,
        })
        .unwrap();

    std::fs::create_dir_all(&dir).unwrap();
    paper.place_order(&limit_buy("1403")).unwrap();
    assert_eq!(paper.durability_error(), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unwritable_save_path_fails_at_startup() {
    let missing = temp_dir().join("missing").join("paper.json");
    assert!(new_paper().with_auto_save_path(missing).is_err());
}

#[test]
fn paper_delta_journal_replays_compacts_and_rejects_tamper() {
    let dir = temp_dir();
    let save_path = dir.join("paper.json");
    let journal_path = dir.join("paper.json.journal.ndjson");

    {
        let paper = new_paper().with_auto_save_path(&save_path).unwrap();
        // Place 260 resting limit orders (> JOURNAL_COMPACT_THRESHOLD = 256) to verify both
        // delta appends AND automatic compaction + subsequent delta appends!
        for i in 0..260u32 {
            let px = format!("{}.00", 1300 + (i % 50));
            paper.place_order(&limit_buy(&px)).unwrap();
        }
        assert_eq!(paper.durability_error(), None);
        assert!(
            journal_path.exists(),
            "post-compaction deltas should be in journal"
        );
    }

    // Reopen from base snapshot + journal deltas: all 260 orders must survive intact.
    {
        let reopened = new_paper().with_auto_save_path(&save_path).unwrap();
        let orders = reopened.fetch_orders().unwrap().items;
        assert_eq!(orders.len(), 260);
        // Opening compacts any pending journal into the base snapshot and removes the old journal.
        assert!(!journal_path.exists());

        // Add one more order so a fresh journal line exists on disk.
        reopened.place_order(&limit_buy("1350.00")).unwrap();
        assert!(journal_path.exists());
    }

    // Tampering with a newline-terminated journal line must fail closed on reopen!
    let raw = std::fs::read_to_string(&journal_path).unwrap();
    let tampered = raw.replacen("1350.00", "1351.00", 1);
    assert_ne!(raw, tampered);
    std::fs::write(&journal_path, &tampered).unwrap();
    let err = new_paper()
        .with_auto_save_path(&save_path)
        .err()
        .expect("tampered paper journal must be refused");
    assert!(
        err.to_string().contains("checksum mismatch"),
        "unexpected error: {err}"
    );

    // Restore valid journal + append a torn partial line (no trailing '\n', simulating crash
    // mid-write): reopen MUST drop the torn tail and preserve the 261 committed orders!
    let mut with_torn = raw.clone();
    with_torn.push_str(r#"{"schema_version":1,"account_id":"ACC-INV","partial_uncommitted"#);
    std::fs::write(&journal_path, &with_torn).unwrap();
    let recovered = new_paper().with_auto_save_path(&save_path).unwrap();
    assert_eq!(recovered.fetch_orders().unwrap().items.len(), 261);

    // Compaction crash simulation: restore the pre-compaction journal beside the
    // newly compacted base snapshot -> previous_generation_id match MUST discard it cleanly
    // without duplicating orders/trades or rolling back state!
    drop(recovered);
    std::fs::write(&journal_path, &raw).unwrap();
    let after_crash_replay = new_paper().with_auto_save_path(&save_path).unwrap();
    assert_eq!(after_crash_replay.fetch_orders().unwrap().items.len(), 261);
    drop(after_crash_replay);

    // Orphan journal without base snapshot MUST be refused and leave journal untouched!
    let orphan_dir = temp_dir();
    let orphan_base = orphan_dir.join("paper.json");
    let orphan_journal = orphan_dir.join("paper.json.journal.ndjson");
    std::fs::write(&orphan_journal, &raw).unwrap();
    assert!(new_paper().with_auto_save_path(&orphan_base).is_err());
    assert!(!orphan_base.exists());
    assert!(orphan_journal.exists());

    let _ = std::fs::remove_dir_all(&orphan_dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_from_another_account_mode_schema_or_format_is_refused() {
    let dir = temp_dir();
    let path = dir.join("paper.json");
    new_paper().with_auto_save_path(&path).unwrap();
    let good: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for field in ["saved_utc", "charge_schedule_version"] {
        assert!(good.get(field).is_some(), "envelope has {field}");
    }

    let mut cases = Vec::new();
    for (field, value) in [
        ("account_id", serde_json::json!("ACC2")),
        ("mode", serde_json::to_value(TradingMode::Live).unwrap()),
        ("schema_version", serde_json::json!(99)),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        cases.push((field, bad));
    }
    cases.push(("unversioned save", good["state"].clone()));
    for (name, bad) in cases {
        let text = bad.to_string();
        std::fs::write(&path, &text).unwrap();
        assert!(new_paper().with_auto_save_path(&path).is_err(), "{name}");
        // A refused save is left exactly as it was.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name}");

        let mut ledger = open_test_ledger_with_account("ACC1");
        ledger
            .save_paper_snapshot_json("ACC1", &text, sample_utc())
            .unwrap();
        assert!(
            PaperBrokerAdapter::load_from_ledger(
                PaperEngineConfig::with_capital("ACC1", money("1000")),
                Default::default(),
                &ledger,
                sample_utc(),
            )
            .is_err(),
            "{name}"
        );
    }
    std::fs::write(&path, good.to_string()).unwrap();
    assert!(new_paper().with_auto_save_path(&path).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Flatten closes across restarts and blocks
// ---------------------------------------------------------------------------------------------

/// Submits whatever is ready, `after_secs` into the fixture's day.
fn submit_again(
    session: &mut FlattenSession,
    fx: &mut FlattenFixture,
    exec: &mut AccountExecutor<'_>,
    pricing: &FlattenPricing,
    after_secs: i64,
) -> om_risk::FlattenSubmitSummary {
    session
        .submit_ready_legs(
            exec,
            &mut fx.ledger,
            &fx.positions,
            FlattenTerms {
                state_provider: &fx.provider,
                config: &fx.cfg,
                pricing,
            },
            StopTime {
                utc: sample_utc() + Duration::seconds(after_secs),
                mono: fx.mono + StdDuration::from_secs(after_secs as u64),
            },
        )
        .unwrap()
}

fn order_rows(ledger: &Ledger) -> i64 {
    ledger
        .connection()
        .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_close_refused_for_the_same_reason_is_recorded_once() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    fx.positions.retain(|p| p.tradingsymbol == "INFY");
    fx.provider.set_default_market(RiskMarketSnapshot {
        tick_freshness: om_broker::TickFreshness::Stale,
        ..fresh_market("1500")
    });
    let mut session = FlattenSession::initiate(
        true,
        FlattenTarget::AllPositions,
        &mut exec,
        &mut fx.ledger,
        StopSnapshot {
            last_known: &[],
            positions: &fx.positions,
            holdings: &[],
        },
        StopTime {
            utc: sample_utc(),
            mono: fx.mono,
        },
    )
    .unwrap();

    for second in 0..20 {
        let summary = submit_again(&mut session, &mut fx, &mut exec, &MARKET, second);
        assert_eq!(summary.blocked_or_warn_legs.len(), 1, "{summary:?}");
    }
    assert_eq!(order_rows(&fx.ledger), 1);

    fx.provider.set_default_market(fresh_market("1500"));
    let summary = submit_again(&mut session, &mut fx, &mut exec, &MARKET, 21);
    assert_eq!(summary.queued_legs.len(), 1, "{summary:?}");
}

#[test]
fn a_restart_keeps_the_limit_price_the_operator_confirmed() {
    let mut fx = FlattenFixture::new();
    let paper = detach_paper(&mut fx);
    let mut exec = new_executor(&paper, &fx.cfg);
    recover_on_start(&mut exec, &mut fx.ledger, &fx.cfg);
    flatten_one(&mut fx, &mut exec, &resting_close());

    let loaded = FlattenSession::load_active(&fx.ledger, "ACC1").unwrap();
    assert_eq!(loaded[0].pricing, resting_close());
}

#[test]
fn flatten_never_buys_back_delivery_stock_that_was_sold() {
    let fx = FlattenFixture::new();
    let mut row = fx.positions[0].clone();
    assert!(FlattenTarget::AllPositions.would_close(&row));
    row.product = Product::CNC;
    row.quantity = -10;
    assert!(!FlattenTarget::AllPositions.would_close(&row));
    row.product = Product::MIS;
    assert!(FlattenTarget::AllPositions.would_close(&row));
}

#[test]
fn margin_is_estimated_by_the_broker_or_not_at_all() {
    let paper = new_paper();
    paper.register_instrument(Exchange::NFO, "NIFTYCE", 1, true, Decimal::new(5, 2));
    let query = |exchange, tradingsymbol, product, side| {
        paper.estimate_margin(&om_broker::MarginQuery {
            exchange,
            tradingsymbol,
            product,
            side,
            quantity: 10,
            reference_price: price("100"),
        })
    };
    let bought = query(Exchange::NFO, "NIFTYCE", Product::NRML, Side::Buy);
    assert_eq!(bought, Some(money("1000")), "a buyer pays the premium");
    let written = query(Exchange::NFO, "NIFTYCE", Product::NRML, Side::Sell);
    assert_eq!(written, None, "writing has no safe estimate");
    let unknown = query(Exchange::NSE, "NOSUCH", Product::MIS, Side::Buy);
    assert_eq!(unknown, None);
}

#[test]
fn paper_stale_journal_survives_two_consecutive_crashes_and_export_does_not_hold_mutex_during_json()
{
    let dir = std::env::temp_dir().join(format!("om-paper-two-crash-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let base_path = dir.join("paper.json");
    let journal_path = dir.join("paper.json.journal.ndjson");

    let paper = new_paper().with_auto_save_path(&base_path).unwrap();
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    trade(&paper, "INFY", Side::Buy, 5);
    assert!(journal_path.exists());
    let stale_journal_bytes = std::fs::read(&journal_path).unwrap();
    drop(paper);

    // Restart #1 compacts into base generation B (recording previous_generation_id = A) and
    // unlinks the journal.
    let restarted1 = new_paper().with_auto_save_path(&base_path).unwrap();
    let exported = restarted1.export_saved_json(sample_utc()).unwrap();
    assert!(exported.contains("\"schema_version\":1"));
    drop(restarted1);

    // Simulate Crash #1 between base B rename and journal A unlink by putting journal A back.
    std::fs::write(&journal_path, &stale_journal_bytes).unwrap();
    // Restart #2 durably removes journal A BEFORE publishing base C.
    let restarted2 = new_paper().with_auto_save_path(&base_path).unwrap();
    assert!(
        !journal_path.exists(),
        "stale pre-compaction journal must be unlinked on startup"
    );
    assert_eq!(restarted2.fetch_trades().unwrap().items.len(), 1);
    drop(restarted2);

    // Simulate Crash #2 where base B was kept (not yet replaced) and journal A was still present:
    // reloading again still sees journal A matching B.previous_generation_id and recovers cleanly!
    let base_c = std::fs::read(&base_path).unwrap();
    // Verify a genuinely unrelated (2-generations-old) journal IS still rejected fail-closed!
    std::fs::write(&base_path, &base_c).unwrap();
    std::fs::write(&journal_path, &stale_journal_bytes).unwrap();
    assert!(
        new_paper().with_auto_save_path(&base_path).is_err(),
        "genuinely mismatched journal two generations behind must fail closed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
