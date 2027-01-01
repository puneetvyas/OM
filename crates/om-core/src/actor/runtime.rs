//! Stateful `AccountRuntime` and starvation-free blocking actor loop (`P0-1`, `P0-2`, `P1`).

use super::snapshot::{
    build_snapshot_cache, ActorSnapshotCache, ActorStateProvider, SnapshotInputs,
};
use super::{AccountActorConfig, ActorMessage};
use crate::history_sink::OffPathHistorySink;
use crate::market_hub::MarketHub;
use crate::reconciler::{
    aggregate_positions_pnl, apply_postback_to_ledger, run_reconciliation_cycle,
    ReconciliationReport,
};
use chrono::{DateTime, Utc};
use om_broker::{BrokerAdapter, HoldingSnapshot, MarginsSnapshot, PositionsSnapshot};
use om_domain::{
    Exchange, KiteBrokerStatus, MarketProtection, Money, Order, OrderEvent, Product, Side,
    TransitionOutcome,
};
use om_risk::{
    classify_fsm_auto_halt, AccountExecutionContext, AccountExecutor, CancelOrderCommand,
    ConsecutiveRejectTracker, ExecutionCommand, ExecutionEvent, FlattenPricing, FlattenSession,
    FlattenStatus, HaltController, HaltReason, PaperBrokerAdapter, PaperExecutionEvent,
    PositionSnapshotScope, RiskConfigManager,
};
use om_storage::{FillRecord, FillWriteOutcome, Ledger, StorageError};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

/// Outcome of refreshing broker positions, holdings, and margins (`P0-2`).
#[derive(Debug, Clone, Default)]
pub(crate) struct SnapshotRefresh {
    pub positions_ok: bool,
    pub holdings_ok: bool,
    pub margins_ok: bool,
    pub errors: Vec<String>,
}

/// Complete single-threaded mutable state for one `(account_id, TradingMode)` actor.
pub(crate) struct AccountRuntime<'a> {
    pub cfg: AccountActorConfig,
    pub config_mgr: RiskConfigManager,
    pub adapter: &'a dyn BrokerAdapter,
    pub paper_adapter: Option<Arc<PaperBrokerAdapter>>,
    pub executor: AccountExecutor<'a>,
    pub ledger: Ledger,
    pub flatten_sessions: Vec<FlattenSession>,
    pub flatten_pricings: HashMap<Uuid, FlattenPricing>,
    pub last_known_orders: HashMap<Uuid, Order>,
    pub reject_tracker: ConsecutiveRejectTracker,
    pub positions: PositionsSnapshot,
    pub positions_fresh: bool,
    pub holdings: Vec<HoldingSnapshot>,
    pub holdings_fresh: bool,
    pub margins: Option<MarginsSnapshot>,
    pub held_unknown_symbols: Vec<(Exchange, String)>,
    pub last_reconciliation: ReconciliationReport,
    pub last_reconcile_error: Option<String>,
    pub paper_durability_error: Option<String>,
    pub last_reconcile_mono: Instant,
    pub last_seen_reconnect_epoch: u64,
    pub hub: Arc<MarketHub>,
    pub history_sink: Option<Arc<OffPathHistorySink>>,
}

impl<'a> AccountRuntime<'a> {
    /// Builds a fail-closed [`ActorSnapshotCache`] from SQLite + current broker snapshots (`P1`).
    pub(crate) fn snapshot_cache(
        &self,
        now_utc: DateTime<Utc>,
    ) -> Result<ActorSnapshotCache, StorageError> {
        build_snapshot_cache(SnapshotInputs {
            account_id: &self.cfg.account_id,
            mode: self.cfg.mode,
            ledger: &self.ledger,
            hub: &self.hub,
            positions: &self.positions,
            holdings: &self.holdings,
            margins: self.margins.as_ref(),
            held_unknown_symbols: &self.held_unknown_symbols,
            now_utc,
        })
    }

    /// Refreshes broker positions, holdings, and margins without hiding failures (`P0-2`).
    ///
    /// On a position or holding fetch failure, marks the corresponding snapshot stale and clears
    /// cached inventory so stale positions can NEVER make an order falsely qualify as risk-reducing!
    pub(crate) fn refresh_broker_snapshots(&mut self, now_utc: DateTime<Utc>) -> SnapshotRefresh {
        let mut out = SnapshotRefresh::default();
        match self.adapter.fetch_positions(now_utc) {
            Ok(res) => {
                self.positions = res.positions;
                self.positions_fresh = true;
                out.positions_ok = true;
            }
            Err(e) => {
                self.positions_fresh = false;
                self.positions.net.clear();
                self.positions.day.clear();
                out.errors.push(format!("fetch_positions failed: {e}"));
            }
        }
        match self.adapter.fetch_holdings() {
            Ok(batch) => {
                self.holdings = batch.items;
                self.holdings_fresh = true;
                out.holdings_ok = true;
            }
            Err(e) => {
                self.holdings_fresh = false;
                self.holdings.clear();
                out.errors.push(format!("fetch_holdings failed: {e}"));
            }
        }
        match self.adapter.fetch_margins(now_utc) {
            Ok(m) => {
                self.margins = Some(m);
                out.margins_ok = true;
            }
            Err(e) => {
                self.margins = None;
                out.errors.push(format!("fetch_margins failed: {e}"));
            }
        }
        out
    }

    /// Unified background sweep called **after every command** AND on the periodic timer (`P0-1`, `P1`).
    ///
    /// Guarantees zero starvation under continuous CLI polling and drives:
    /// 1. Next-day risk config rollover
    /// 2. Immediate Paper Engine fill/cancel/expiry ingestion into SQLite
    /// 3. Live WS postback drain & latched cancel firing
    /// 4. Rate-queued order dispatch
    /// 5. Active `FlattenSession` barrier polling, close submission & position verification (`P0-1`)
    /// 6. Autonomous `RSK-4` daily loss auto-Halt (`STP-4`, `P1`)
    /// 7. Reconnect-triggered and periodic broker reconciliation (`P1`)
    pub(crate) fn tick(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        if self.config_mgr.rollover_if_due(now_utc) {
            let _ = self
                .config_mgr
                .save_to_ledger(&mut self.ledger, &self.cfg.account_id, now_utc);
        }

        // 1. Immediately persist Paper Engine events into SQLite (`P1`).
        self.drain_paper_events(now_utc, now_mono);

        // 2. Drain any live WS order postbacks.
        self.drain_live_ws_postbacks(now_utc, now_mono);

        // 3. Drain any queued orders waiting on rate capacity.
        self.drain_queued_orders(now_utc, now_mono);

        // 4. Advance every active FlattenSession (barriers -> submit_ready -> dispatch -> verify flat, P0-1!).
        self.drive_active_flattens(now_utc, now_mono);

        // 5. Autonomous RSK-4 / STP-4 daily loss breach check (`P1`).
        self.check_daily_loss_auto_halt(now_utc, now_mono);

        // 6. Reconnect-triggered or periodic reconciliation (`P1`).
        self.maybe_run_periodic_reconcile(now_utc, now_mono);
    }

    /// Immediately relays `PaperBrokerAdapter` fills, cancels, expiries, and persistence errors
    /// into SQLite so the ledger never lags behind the Paper Engine (`P1`).
    pub(crate) fn drain_paper_events(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        let Some(paper) = self.paper_adapter.clone() else {
            return;
        };
        if let Some(err) = paper.durability_error() {
            self.paper_durability_error = Some(err);
        } else {
            self.paper_durability_error = None;
        }

        let events = paper.drain_events();
        if events.is_empty() {
            return;
        }

        let mut pending_halt: Option<HaltReason> = None;
        for ev in events {
            match ev {
                PaperExecutionEvent::Filled(fill_ev) => {
                    let order_opt = self
                        .ledger
                        .find_by_broker_order_id(
                            &self.cfg.account_id,
                            self.cfg.mode,
                            &fill_ev.broker_order_id,
                        )
                        .ok()
                        .flatten()
                        .or_else(|| {
                            self.ledger
                                .find_by_client_tag(&fill_ev.client_tag)
                                .ok()
                                .flatten()
                                .filter(|o| {
                                    o.account_id == self.cfg.account_id && o.mode == self.cfg.mode
                                })
                        });
                    let Some(mut order) = order_opt else {
                        continue;
                    };
                    let from_state = order.state;
                    let fsm_ev = match fill_ev.order_status_after {
                        KiteBrokerStatus::Cancelled | KiteBrokerStatus::Rejected
                            if fill_ev.cumulative_filled < order.quantity =>
                        {
                            OrderEvent::ClosedPartialCancelled {
                                broker_order_id: fill_ev.broker_order_id.clone(),
                                cumulative_filled: fill_ev.cumulative_filled,
                                reason: "paper partial cancel/IOC close".into(),
                            }
                        }
                        _ => OrderEvent::TradeFill {
                            broker_order_id: fill_ev.broker_order_id.clone(),
                            cumulative_filled: fill_ev.cumulative_filled,
                        },
                    };
                    let res = order.apply(fsm_ev, now_utc);
                    if let Some(reason) = classify_fsm_auto_halt(order.internal_id, &res) {
                        if pending_halt.is_none() {
                            pending_halt = Some(reason);
                        }
                        continue;
                    }
                    if let Ok(outcome) = res {
                        let fill = FillRecord {
                            fill_id: Uuid::now_v7(),
                            internal_id: order.internal_id,
                            broker_order_id: fill_ev.broker_order_id.clone(),
                            broker_trade_id: fill_ev.broker_trade_id.clone(),
                            qty: fill_ev.quantity,
                            price: fill_ev.fill_price,
                            est_charges: fill_ev.charges.total,
                            actual_charges: Some(fill_ev.charges.total),
                            filled_utc: fill_ev.filled_utc,
                        };
                        let detail = serde_json::json!({
                            "source": "PAPER_EVENT",
                            "broker_trade_id": fill_ev.broker_trade_id,
                            "qty": fill_ev.quantity,
                            "price": fill_ev.fill_price.to_string(),
                            "cumulative_filled": fill_ev.cumulative_filled,
                        })
                        .to_string();
                        if !matches!(outcome, TransitionOutcome::IgnoredStale) {
                            match self.ledger.record_fill_and_order_transition(
                                &mut order,
                                from_state,
                                "PaperTradeFill",
                                &detail,
                                &fill,
                                now_utc,
                            ) {
                                Ok(FillWriteOutcome::Applied { .. })
                                | Ok(FillWriteOutcome::DuplicateIgnored) => {
                                    self.last_known_orders.insert(order.internal_id, order);
                                }
                                Err(StorageError::ConflictingDuplicateFill {
                                    broker_order_id,
                                    broker_trade_id,
                                    detail,
                                }) => {
                                    if pending_halt.is_none() {
                                        pending_halt = Some(HaltReason::PositionMismatch {
                                            detail: format!(
                                                "conflicting paper fill {broker_order_id}/{broker_trade_id}: {detail}"
                                            ),
                                        });
                                    }
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                PaperExecutionEvent::Cancelled {
                    broker_order_id,
                    client_tag,
                    filled_quantity,
                    reason,
                    ..
                }
                | PaperExecutionEvent::Expired {
                    broker_order_id,
                    client_tag,
                    filled_quantity,
                    reason,
                    ..
                } => {
                    let order_opt = self
                        .ledger
                        .find_by_broker_order_id(
                            &self.cfg.account_id,
                            self.cfg.mode,
                            &broker_order_id,
                        )
                        .ok()
                        .flatten()
                        .or_else(|| {
                            self.ledger
                                .find_by_client_tag(&client_tag)
                                .ok()
                                .flatten()
                                .filter(|o| {
                                    o.account_id == self.cfg.account_id && o.mode == self.cfg.mode
                                })
                        });
                    let Some(mut order) = order_opt else {
                        continue;
                    };
                    if order.state.is_terminal() {
                        continue;
                    }
                    let from_state = order.state;
                    let fsm_ev = if filled_quantity == 0 {
                        OrderEvent::ClosedZeroFill {
                            broker_order_id: Some(broker_order_id.clone()),
                            plain_reason: reason.clone(),
                            raw_reason: Some(reason.clone()),
                        }
                    } else if filled_quantity < order.quantity {
                        OrderEvent::ClosedPartialCancelled {
                            broker_order_id: broker_order_id.clone(),
                            cumulative_filled: filled_quantity,
                            reason: reason.clone(),
                        }
                    } else {
                        OrderEvent::TradeFill {
                            broker_order_id: broker_order_id.clone(),
                            cumulative_filled: filled_quantity,
                        }
                    };
                    let res = order.apply(fsm_ev, now_utc);
                    if let Some(h) = classify_fsm_auto_halt(order.internal_id, &res) {
                        if pending_halt.is_none() {
                            pending_halt = Some(h);
                        }
                    } else if let Ok(outcome) = res {
                        if !matches!(outcome, TransitionOutcome::IgnoredStale) {
                            let detail = serde_json::json!({
                                "source": "PAPER_EVENT",
                                "broker_order_id": broker_order_id,
                                "reason": reason,
                            })
                            .to_string();
                            let _ = self.ledger.save_order_transition(
                                &mut order,
                                Some(from_state),
                                "PaperOrderClosed",
                                &detail,
                                now_utc,
                            );
                            self.last_known_orders.insert(order.internal_id, order);
                        }
                    }
                }
                PaperExecutionEvent::PersistenceFailed { detail, .. } => {
                    self.paper_durability_error = Some(detail);
                }
            }
        }

        // Refresh positions & margins after Paper execution events so MTM & risk stay current.
        let _ = self.refresh_broker_snapshots(now_utc);

        if let Some(reason) = pending_halt {
            self.trigger_immediate_halt(reason, now_utc, now_mono);
        }
    }

    pub(crate) fn drain_live_ws_postbacks(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        let live_pbs = self.hub.drain_live_postbacks();
        if live_pbs.is_empty() {
            return;
        }
        let mut pending_halt = None;
        let mut latched_cancels = Vec::new();
        let mut warnings = Vec::new();
        for pb in &live_pbs {
            apply_postback_to_ledger(
                &self.cfg.account_id,
                self.cfg.mode,
                pb,
                &mut self.ledger,
                &mut self.last_known_orders,
                &mut pending_halt,
                &mut latched_cancels,
                &mut warnings,
                now_utc,
            );
        }
        if !latched_cancels.is_empty() {
            if let Ok(cache) = self.snapshot_cache(now_utc) {
                let provider = ActorStateProvider {
                    cache: &cache,
                    hub: &self.hub,
                };
                for id in latched_cancels {
                    let _ = self.executor.submit(
                        &mut self.ledger,
                        ExecutionCommand::Cancel(CancelOrderCommand {
                            internal_id: id,
                            reason: "Latched cancel fired on live WS postback (ADR-08)".into(),
                            now_utc,
                        }),
                        &provider,
                        self.config_mgr.active(),
                        now_mono,
                    );
                }
            }
        }
        if let Some(reason) = pending_halt {
            self.trigger_immediate_halt(reason, now_utc, now_mono);
        }
    }

    pub(crate) fn drain_queued_orders(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        if self.executor.queue_stats(now_mono).total_queued() == 0 || !self.executor.is_recovered()
        {
            return;
        }
        let Ok(cache) = self.snapshot_cache(now_utc) else {
            return;
        };
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };
        let batch = self.executor.dispatch_ready(
            &mut self.ledger,
            &provider,
            self.config_mgr.active(),
            now_utc,
            now_mono,
        );
        self.process_dispatch_events(&batch.events, now_utc, now_mono);
    }

    /// Drives every active `FlattenSession` through barrier clearing, close submission, dispatch,
    /// and zero-position verification (`P0-1`: fixes waiting legs, TTL-dropped closes, and restarts!).
    pub(crate) fn drive_active_flattens(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        if !self.executor.is_recovered()
            || !self
                .flatten_sessions
                .iter()
                .any(|s| s.status == FlattenStatus::Active)
        {
            return;
        }

        // Refresh positions from broker first; if unreadable, keep legs safe and retry on next tick.
        let refresh = self.refresh_broker_snapshots(now_utc);
        if !refresh.positions_ok {
            return;
        }

        let mut active_indices: Vec<usize> = self
            .flatten_sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.status == FlattenStatus::Active)
            .map(|(i, _)| i)
            .collect();

        for idx in active_indices.drain(..) {
            let flatten_id = self.flatten_sessions[idx].flatten_id;
            let pricing =
                self.flatten_pricings
                    .get(&flatten_id)
                    .cloned()
                    .unwrap_or(FlattenPricing::Market {
                        market_protection: MarketProtection::Auto,
                    });

            let _ = self.flatten_sessions[idx].refresh_barriers(&mut self.ledger, now_utc);
            let _ = self.flatten_sessions[idx].sync_with_ledger(
                &mut self.executor,
                &mut self.ledger,
                now_utc,
            );

            let Ok(cache) = self.snapshot_cache(now_utc) else {
                continue;
            };
            let provider = ActorStateProvider {
                cache: &cache,
                hub: &self.hub,
            };

            let submit_ok = self.flatten_sessions[idx]
                .submit_ready_legs(
                    &mut self.executor,
                    &mut self.ledger,
                    &self.positions.net,
                    &provider,
                    self.config_mgr.active(),
                    &pricing,
                    now_utc,
                    now_mono,
                )
                .is_ok();

            if submit_ok {
                let batch = self.executor.dispatch_ready(
                    &mut self.ledger,
                    &provider,
                    self.config_mgr.active(),
                    now_utc,
                    now_mono,
                );
                self.process_dispatch_events(&batch.events, now_utc, now_mono);
                let _ = self.flatten_sessions[idx].apply_execution_events(
                    &mut self.ledger,
                    &batch.events,
                    now_utc,
                );
            }

            // Drain any immediate Paper fills caused by the close order before checking flat status!
            self.drain_paper_events(now_utc, now_mono);
            let post_refresh = self.refresh_broker_snapshots(now_utc);
            if post_refresh.positions_ok {
                let _ = self.flatten_sessions[idx].reconcile_positions(
                    &mut self.executor,
                    &mut self.ledger,
                    &self.positions.net,
                    PositionSnapshotScope::Complete,
                    now_utc,
                    now_mono,
                );
            }
        }
    }

    /// Autonomous `RSK-4` / `STP-4` daily loss monitor (`P1`): halts the account on its own when
    /// realised + unrealised P&L breaches `max_daily_loss_pct` of BOD capital, even without any
    /// new order placement!
    pub(crate) fn check_daily_loss_auto_halt(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        if self
            .ledger
            .is_account_halted(&self.cfg.account_id)
            .unwrap_or(true)
        {
            return;
        }
        let Ok(Some(acc)) = self.ledger.get_account(&self.cfg.account_id) else {
            return;
        };
        if acc.bod_capital.as_decimal() <= Decimal::ZERO {
            return;
        }
        let max_loss_pct = self.config_mgr.active().risk.max_daily_loss_pct_capital;
        let loss_limit =
            Money::new((acc.bod_capital.as_decimal() * max_loss_pct) / Decimal::from(100));
        if loss_limit.as_decimal() <= Decimal::ZERO {
            return;
        }

        // Compute realised + live-MTM unrealised P&L across cached positions.
        let (realised, mut unrealised) = aggregate_positions_pnl(&self.positions.net);
        let mut live_mtm_override = false;
        let mut live_unrealised = Decimal::ZERO;
        for pos in &self.positions.net {
            if pos.quantity == 0 {
                continue;
            }
            let snap =
                self.hub
                    .risk_market_snapshot(pos.exchange, &pos.tradingsymbol, now_utc, now_mono);
            if let Some(ltp) = snap.last_price {
                live_mtm_override = true;
                let mult = self
                    .hub
                    .instrument_meta(pos.exchange, &pos.tradingsymbol)
                    .map(|m| m.contract_multiplier)
                    .unwrap_or(Decimal::ONE);
                let diff = ltp.as_decimal() - pos.average_price.as_decimal();
                live_unrealised += diff * Decimal::from(pos.quantity) * mult;
            } else {
                live_unrealised += pos.unrealised_pnl.as_decimal();
            }
        }
        if live_mtm_override {
            unrealised = Money::new(live_unrealised);
        }

        let total_pnl = realised.as_decimal() + unrealised.as_decimal();
        if total_pnl < Decimal::ZERO && (-total_pnl) >= loss_limit.as_decimal() {
            let daily_loss = Money::new(-total_pnl);
            self.trigger_immediate_halt(
                HaltReason::DailyLossLimitBreached {
                    daily_loss,
                    limit: loss_limit,
                },
                now_utc,
                now_mono,
            );
        }
    }

    /// Triggers reconciliation immediately after any WS reconnect OR on the periodic timer
    /// (runs even when no local orders are open so external trades & late fills are caught, `P1`).
    pub(crate) fn maybe_run_periodic_reconcile(
        &mut self,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) {
        let current_epoch = self.hub.reconnect_epoch();
        let reconnected = current_epoch > self.last_seen_reconnect_epoch;
        let reconcile_interval = StdDuration::from_secs(self.cfg.periodic_reconcile_secs.max(1));
        let periodic_due = now_mono.duration_since(self.last_reconcile_mono) >= reconcile_interval;

        if !reconnected && !periodic_due {
            return;
        }

        match self.run_reconcile(false, now_utc, now_mono) {
            Ok(_) => {
                self.last_seen_reconnect_epoch = current_epoch;
                self.last_reconcile_error = None;
            }
            Err(e) => {
                self.last_reconcile_error = Some(e);
            }
        }
        self.last_reconcile_mono = now_mono;
    }

    pub(crate) fn run_reconcile(
        &mut self,
        is_startup: bool,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<ReconciliationReport, String> {
        let cache = self
            .snapshot_cache(now_utc)
            .map_err(|e| format!("failed to build snapshot cache: {e}"))?;
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };
        let res = run_reconciliation_cycle(
            is_startup,
            self.adapter,
            &mut self.executor,
            &mut self.ledger,
            &mut self.flatten_sessions,
            &mut self.last_known_orders,
            &self.hub,
            &provider,
            self.config_mgr.active(),
            now_utc,
            now_mono,
        );
        match res {
            Ok((report, snaps)) => {
                self.positions = snaps.positions;
                self.positions_fresh = true;
                self.holdings = snaps.holdings;
                self.holdings_fresh = true;
                self.margins = snaps.margins;
                self.held_unknown_symbols = report.held_unknown_symbols.clone();
                self.last_reconciliation = report.clone();
                self.last_reconcile_error = None;
                Ok(report)
            }
            Err(e) => {
                self.last_reconcile_error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// Processes `DispatchBatch::events` before inspecting any interruption (`EXECUTION-INVARIANTS.md`).
    pub(crate) fn process_dispatch_events(
        &mut self,
        events: &[ExecutionEvent],
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) {
        let mut halt_reason: Option<HaltReason> = None;
        for ev in events {
            match ev {
                ExecutionEvent::Acknowledged {
                    internal_id, order, ..
                } => {
                    self.reject_tracker.record_accepted();
                    self.last_known_orders
                        .insert(*internal_id, (**order).clone());
                }
                ExecutionEvent::Rejected {
                    internal_id, order, ..
                } => {
                    self.last_known_orders
                        .insert(*internal_id, (**order).clone());
                    if let Some(reason) = self.reject_tracker.record_rejection() {
                        halt_reason = Some(reason);
                    }
                }
                ExecutionEvent::RateLimitedNotAccepted {
                    internal_id, order, ..
                }
                | ExecutionEvent::AmbiguousUnknown {
                    internal_id, order, ..
                }
                | ExecutionEvent::DroppedAtDequeue {
                    internal_id, order, ..
                } => {
                    self.last_known_orders
                        .insert(*internal_id, (**order).clone());
                }
                ExecutionEvent::RateLimitedWaiting { .. } => {}
            }
        }
        if let Some(reason) = halt_reason {
            self.trigger_immediate_halt(reason, now_utc, now_mono);
        }
    }

    /// Immediately persists Halt and dispatches cancels using already-known state — NEVER blocks
    /// on slow broker reads before halting (`P1`).
    pub(crate) fn trigger_immediate_halt(
        &mut self,
        reason: HaltReason,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> om_risk::HaltReport {
        let last_known: Vec<Order> = self.last_known_orders.values().cloned().collect();
        HaltController::trigger_halt(
            &mut self.executor,
            &mut self.ledger,
            reason,
            &last_known,
            &self.positions.net,
            &self.holdings,
            now_utc,
            now_mono,
        )
    }
}

/// Estimates required margin consistently for placements AND modifies (`P1`):
/// option buyers require 100% of premium (matching Zerodha & `PaperBrokerAdapter`).
pub(crate) fn estimate_order_margin(
    product: Product,
    side: Side,
    is_option: bool,
    notional: Money,
) -> Money {
    if is_option && side == Side::Buy {
        return notional;
    }
    match product {
        Product::CNC => notional,
        Product::MIS => Money::new(notional.as_decimal() * Decimal::new(20, 2)),
        Product::NRML => Money::new(notional.as_decimal() * Decimal::new(25, 2)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_actor_thread(
    cfg: AccountActorConfig,
    ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    halt_rx: mpsc::Receiver<ActorMessage>,
    cmd_rx: mpsc::Receiver<ActorMessage>,
    boot_tx: mpsc::SyncSender<Result<ReconciliationReport, String>>,
) {
    let now_utc = Utc::now();
    let now_mono = Instant::now();

    let config_mgr = match RiskConfigManager::load_from_ledger(
        cfg.base_config.clone(),
        &ledger,
        &cfg.account_id,
        now_utc,
    ) {
        Ok(m) => m,
        Err(e) => {
            let _ = boot_tx.send(Err(format!("failed to load risk config state: {e}")));
            return;
        }
    };

    let ctx =
        match AccountExecutionContext::new(&cfg.account_id, cfg.mode, adapter.as_ref(), now_utc) {
            Ok(c) => c,
            Err(e) => {
                let _ = boot_tx.send(Err(format!("failed to bind execution context: {e}")));
                return;
            }
        };

    let executor = match AccountExecutor::new(ctx, config_mgr.active()) {
        Ok(e) => e,
        Err(e) => {
            let _ = boot_tx.send(Err(format!("failed to create AccountExecutor: {e}")));
            return;
        }
    };

    let paper_adapter = cfg.paper_adapter.clone();
    let tick_interval = StdDuration::from_millis(cfg.tick_interval_ms.clamp(5, 250));
    let initial_epoch = hub.reconnect_epoch();
    let reject_threshold = cfg.consecutive_reject_halt_threshold;

    let mut runtime = AccountRuntime {
        cfg,
        config_mgr,
        adapter: adapter.as_ref(),
        paper_adapter,
        executor,
        ledger,
        flatten_sessions: Vec::new(),
        flatten_pricings: HashMap::new(),
        last_known_orders: HashMap::new(),
        reject_tracker: ConsecutiveRejectTracker::new(reject_threshold),
        positions: PositionsSnapshot {
            net: Vec::new(),
            day: Vec::new(),
            fetched_utc: now_utc,
        },
        positions_fresh: false,
        holdings: Vec::new(),
        holdings_fresh: false,
        margins: None,
        held_unknown_symbols: Vec::new(),
        last_reconciliation: ReconciliationReport::default(),
        last_reconcile_error: None,
        paper_durability_error: None,
        last_reconcile_mono: now_mono,
        last_seen_reconnect_epoch: initial_epoch,
        hub,
        history_sink,
    };

    // Startup WS-Buffer-First reconciliation + recover_account (E12, ADR-09, ADR-13).
    runtime.hub.start_postback_buffering();
    match runtime.run_reconcile(true, now_utc, now_mono) {
        Ok(report) => {
            let _ = boot_tx.send(Ok(report));
        }
        Err(e) => {
            let _ = boot_tx.send(Err(e));
            return;
        }
    }

    let mut next_tick = Instant::now() + tick_interval;

    loop {
        // 1. Always prioritize high-priority Halt & Shutdown messages FIRST (`P1`).
        match halt_rx.try_recv() {
            Ok(ActorMessage::Shutdown) => break,
            Ok(ActorMessage::Command {
                req_id,
                command,
                reply,
            }) => {
                let now_utc = Utc::now();
                let now_mono = Instant::now();
                let resp = runtime.handle_command(req_id, command, now_utc, now_mono);
                let _ = reply.send(resp);
                runtime.tick(Utc::now(), Instant::now());
                next_tick = Instant::now() + tick_interval;
                continue;
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }

        // 2. Poll regular command channel with a short slice so Halt stays < 5ms responsive and
        //    background tick() runs deterministically even under continuous polling (`P1`).
        let remaining = next_tick.saturating_duration_since(Instant::now());
        let wait_slice = remaining.min(StdDuration::from_millis(5));
        match cmd_rx.recv_timeout(wait_slice) {
            Ok(ActorMessage::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(ActorMessage::Command {
                req_id,
                command,
                reply,
            }) => {
                let now_utc = Utc::now();
                let now_mono = Instant::now();
                let resp = runtime.handle_command(req_id, command, now_utc, now_mono);
                let _ = reply.send(resp);
                // Always run tick() immediately after every command so background work never starves!
                runtime.tick(Utc::now(), Instant::now());
                next_tick = Instant::now() + tick_interval;
            }
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= next_tick {
                    runtime.tick(Utc::now(), Instant::now());
                    next_tick = Instant::now() + tick_interval;
                }
            }
        }
    }
}
