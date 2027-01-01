//! Dedicated blocking per-account execution actor (`AGENTS.md`, `EXECUTION-INVARIANTS.md`).
//!
//! Architectural boundary:
//! - `om-risk` (`AccountExecutor`, `HaltController`, `FlattenSession`) and `om-storage` (`Ledger`)
//!   are synchronous by design.
//! - Each `(account_id, TradingMode)` runs on its own dedicated OS thread (`std::thread::spawn`)
//!   and NEVER touches a Tokio async worker thread.
//! - The async IPC server communicates with the actor exclusively via bounded channels + oneshot
//!   reply handles.

use crate::history_sink::OffPathHistorySink;
use crate::ipc::{
    exit_code_for_broker_error, exit_code_for_execution_error, exit_code_for_stop_error,
    exit_codes, IpcCommand, IpcResponse, ModifyOrderParams, PlaceOrderParams,
};
use crate::market_hub::MarketHub;
use crate::reconciler::{
    aggregate_positions_pnl, apply_postback_to_ledger, run_reconciliation_cycle,
    ReconciliationReport,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use om_broker::{
    ist_offset, run_premarket_checks, BrokerAdapter, HoldingSnapshot, MarginsSnapshot,
    MarketCalendar, PositionEntry, PositionsSnapshot, PreMarketInputs, SntpMeasurement,
};
use om_domain::{
    Exchange, MarketProtection, Money, OmConfig, Order, OrderSource, OrderState, OrderType, Price,
    Product, TradingMode,
};
use om_risk::{
    holdings_to_risk_summaries, AccountExecutionContext, AccountExecutor, CancelOrderCommand,
    ConsecutiveRejectTracker, ExecutionCommand, ExecutionEvent, ExecutionStateProvider,
    FlattenPricing, FlattenSession, FlattenStatus, FlattenTarget, HaltController, HaltReason,
    InstrumentMeta, PositionSnapshotScope, RecentOrderSignature, ReplaceOrderCommand, RiskAction,
    RiskConfigManager, RiskEvaluationRequest, RiskGate, RiskMarketSnapshot, RiskOverrides,
    RiskPortfolioSnapshot, SubmissionReceipt, SymbolPositionSummary, WorkingOrderSummary,
};
use om_storage::Ledger;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

/// Configuration bundle passed when spawning an [`AccountActorHandle`].
pub struct AccountActorConfig {
    pub account_id: String,
    pub mode: TradingMode,
    pub base_config: OmConfig,
    pub calendar: MarketCalendar,
    pub registered_static_ips: Vec<String>,
    pub observed_egress_ip: Option<String>,
    pub clock_measurement: Option<SntpMeasurement>,
    pub periodic_reconcile_secs: u64,
    pub consecutive_reject_halt_threshold: u32,
}

impl AccountActorConfig {
    pub fn paper_default(account_id: impl Into<String>, base_config: OmConfig) -> Self {
        Self {
            account_id: account_id.into(),
            mode: TradingMode::Paper,
            base_config,
            calendar: MarketCalendar::default(),
            registered_static_ips: Vec::new(),
            observed_egress_ip: None,
            clock_measurement: None,
            periodic_reconcile_secs: 60,
            consecutive_reject_halt_threshold: 5,
        }
    }
}

enum ActorMessage {
    Command {
        req_id: String,
        command: IpcCommand,
        reply: oneshot::Sender<IpcResponse>,
    },
    Shutdown,
}

/// Async-friendly handle to a dedicated blocking per-account execution actor thread.
#[derive(Clone)]
pub struct AccountActorHandle {
    account_id: String,
    mode: TradingMode,
    tx: SyncSender<ActorMessage>,
}

/// Guard holding the actor thread handle so tests and daemon shutdown join cleanly.
pub struct AccountActorGuard {
    handle: AccountActorHandle,
    thread: Option<JoinHandle<()>>,
}

impl AccountActorGuard {
    pub fn handle(&self) -> AccountActorHandle {
        self.handle.clone()
    }

    pub fn shutdown(mut self) {
        let _ = self.handle.tx.send(ActorMessage::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AccountActorGuard {
    fn drop(&mut self) {
        let _ = self.handle.tx.send(ActorMessage::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl AccountActorHandle {
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn mode(&self) -> TradingMode {
        self.mode
    }

    /// Sends one IPC command to the blocking actor thread and awaits its structured response.
    pub async fn execute(&self, req_id: String, command: IpcCommand) -> IpcResponse {
        let (reply_tx, reply_rx) = oneshot::channel();
        let msg = ActorMessage::Command {
            req_id: req_id.clone(),
            command,
            reply: reply_tx,
        };
        if self.tx.try_send(msg).is_err() {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_UNAVAILABLE",
                format!(
                    "account actor ({}/{:?}) queue is full or stopped",
                    self.account_id, self.mode
                ),
                None,
            );
        }
        match reply_rx.await {
            Ok(resp) => resp,
            Err(_) => IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_CLOSED",
                format!(
                    "account actor ({}/{:?}) terminated before replying",
                    self.account_id, self.mode
                ),
                None,
            ),
        }
    }
}

/// Spawns one dedicated blocking OS thread owning `Ledger`, `BrokerAdapter`, and `AccountExecutor`.
///
/// Startup runs WS-Buffer-First reconciliation + `recover_account` before serving commands (E12).
pub fn spawn_account_actor(
    cfg: AccountActorConfig,
    ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
) -> Result<(AccountActorGuard, ReconciliationReport), String> {
    let account_id = cfg.account_id.clone();
    let mode = cfg.mode;
    let (tx, rx) = mpsc::sync_channel::<ActorMessage>(256);
    let (boot_tx, boot_rx) = mpsc::sync_channel::<Result<ReconciliationReport, String>>(1);

    let thread_name = format!("om-actor-{}-{:?}", account_id, mode);
    let handle_clone = AccountActorHandle {
        account_id: account_id.clone(),
        mode,
        tx: tx.clone(),
    };

    let thread = thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            run_actor_thread(cfg, ledger, adapter, hub, history_sink, rx, boot_tx);
        })
        .map_err(|e| format!("failed to spawn account actor thread: {e}"))?;

    let boot_report = boot_rx
        .recv()
        .map_err(|_| "account actor thread exited during startup".to_string())??;

    Ok((
        AccountActorGuard {
            handle: handle_clone,
            thread: Some(thread),
        },
        boot_report,
    ))
}

struct ActorSnapshotCache {
    bod_capital: Money,
    is_halted: bool,
    held_unknown_symbols: Vec<(Exchange, String)>,
    positions: PositionsSnapshot,
    holdings: Vec<HoldingSnapshot>,
    margins: Option<MarginsSnapshot>,
    working_orders: Vec<WorkingOrderSummary>,
    orders_today_count: u32,
    recent_orders: Vec<RecentOrderSignature>,
}

struct ActorStateProvider<'a> {
    cache: &'a ActorSnapshotCache,
    hub: &'a MarketHub,
}

impl ExecutionStateProvider for ActorStateProvider<'_> {
    fn portfolio_snapshot(&self, _now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        let (realised_pnl, unrealised_pnl) = aggregate_positions_pnl(&self.cache.positions.net);
        let net_positions: Vec<SymbolPositionSummary> = self
            .cache
            .positions
            .net
            .iter()
            .filter(|p| p.quantity != 0)
            .map(|p| {
                let meta = self.hub.instrument_meta(p.exchange, &p.tradingsymbol);
                let underlying = meta
                    .as_ref()
                    .map(|m| m.underlying.clone())
                    .unwrap_or_else(|| p.tradingsymbol.clone());
                let mult = meta
                    .as_ref()
                    .map(|m| m.contract_multiplier)
                    .unwrap_or(Decimal::ONE);
                let exposure = Money::new(
                    p.last_price.as_decimal() * Decimal::from(p.quantity.unsigned_abs()) * mult,
                );
                SymbolPositionSummary {
                    exchange: p.exchange,
                    tradingsymbol: p.tradingsymbol.clone(),
                    underlying,
                    product: p.product,
                    net_qty: p.quantity,
                    exposure,
                }
            })
            .collect();

        let cnc_holdings = holdings_to_risk_summaries(&self.cache.holdings);

        RiskPortfolioSnapshot {
            bod_capital: self.cache.bod_capital,
            is_halted: self.cache.is_halted,
            held_unknown_symbols: self.cache.held_unknown_symbols.clone(),
            realised_pnl,
            unrealised_pnl,
            margins: self.cache.margins.clone(),
            net_positions,
            cnc_holdings,
            working_orders: self.cache.working_orders.clone(),
            orders_today_count: self.cache.orders_today_count,
            recent_orders: self.cache.recent_orders.clone(),
        }
    }

    fn market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot {
        self.hub
            .risk_market_snapshot(exchange, tradingsymbol, now_utc, now_mono)
    }

    fn instrument_meta(&self, exchange: Exchange, tradingsymbol: &str) -> Option<InstrumentMeta> {
        self.hub.instrument_meta(exchange, tradingsymbol)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_cache(
    account_id: &str,
    mode: TradingMode,
    ledger: &Ledger,
    hub: &MarketHub,
    positions: &PositionsSnapshot,
    holdings: &[HoldingSnapshot],
    margins: Option<&MarginsSnapshot>,
    held_unknown_symbols: &[(Exchange, String)],
    now_utc: DateTime<Utc>,
) -> ActorSnapshotCache {
    let bod_capital = ledger
        .get_account(account_id)
        .ok()
        .flatten()
        .map(|a| a.bod_capital)
        .unwrap_or(Money::ZERO);
    let is_halted = ledger.is_account_halted(account_id).unwrap_or(true);

    // Every order from RiskCheck onwards must be in working_orders (EXECUTION-INVARIANTS.md).
    let open_orders = ledger
        .load_open_orders(account_id, mode)
        .unwrap_or_default();
    let mut held = held_unknown_symbols.to_vec();
    let mut working_orders = Vec::new();
    for o in &open_orders {
        if matches!(o.state, OrderState::Unknown { escalated: true }) {
            held.push((o.exchange, o.tradingsymbol.clone()));
        }
        if matches!(
            o.state,
            OrderState::RiskCheck
                | OrderState::Submitting
                | OrderState::Unknown { .. }
                | OrderState::Acknowledged
                | OrderState::PartiallyFilled
        ) {
            let max_rem = o.max_remaining_quantity();
            if max_rem > 0 {
                let meta = hub.instrument_meta(o.exchange, &o.tradingsymbol);
                let underlying = meta
                    .as_ref()
                    .map(|m| m.underlying.clone())
                    .unwrap_or_else(|| o.tradingsymbol.clone());
                let mult = meta
                    .as_ref()
                    .map(|m| m.contract_multiplier)
                    .unwrap_or(Decimal::ONE);
                let ref_price = o
                    .price
                    .or(o.trigger_price)
                    .or_else(|| {
                        hub.risk_market_snapshot(
                            o.exchange,
                            &o.tradingsymbol,
                            now_utc,
                            Instant::now(),
                        )
                        .last_price
                    })
                    .map(|p| p.as_decimal())
                    .unwrap_or(Decimal::ZERO);
                let reserved = o
                    .in_flight
                    .pending_replace
                    .as_ref()
                    .map(|pr| pr.reserved_exposure)
                    .filter(|m| m.as_decimal() > Decimal::ZERO)
                    .unwrap_or_else(|| Money::new(ref_price * Decimal::from(max_rem) * mult));
                working_orders.push(WorkingOrderSummary {
                    internal_id: o.internal_id,
                    exchange: o.exchange,
                    tradingsymbol: o.tradingsymbol.clone(),
                    underlying,
                    side: o.side,
                    product: o.product,
                    max_remaining_qty: max_rem,
                    reserved_exposure: reserved,
                });
            }
        }
    }
    held.sort_by(|a, b| {
        format!("{:?}", a.0)
            .cmp(&format!("{:?}", b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    held.dedup();

    // IST midnight boundary for RSK-9 daily order count.
    let ist = ist_offset();
    let today_ist = now_utc.with_timezone(&ist).date_naive();
    let start_of_day_utc = ist
        .from_local_datetime(&today_ist.and_hms_opt(0, 0, 0).expect("valid midnight"))
        .single()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or(now_utc - Duration::hours(24));

    let orders_today_count = ledger
        .count_orders_since(account_id, mode, start_of_day_utc)
        .unwrap_or(0);

    let recent_cutoff = now_utc - Duration::seconds(10);
    let recent_orders: Vec<RecentOrderSignature> = ledger
        .list_orders_for_account(account_id, mode, 32)
        .unwrap_or_default()
        .into_iter()
        .filter(|o| {
            !matches!(o.state, OrderState::Draft | OrderState::Blocked)
                && o.created_utc >= recent_cutoff
        })
        .map(|o| RecentOrderSignature {
            internal_id: o.internal_id,
            request_id: o.request_id,
            exchange: o.exchange,
            tradingsymbol: o.tradingsymbol,
            side: o.side,
            quantity: o.quantity,
            submitted_utc: o.submitted_utc.unwrap_or(o.created_utc),
        })
        .collect();

    ActorSnapshotCache {
        bod_capital,
        is_halted,
        held_unknown_symbols: held,
        positions: positions.clone(),
        holdings: holdings.to_vec(),
        margins: margins.cloned(),
        working_orders,
        orders_today_count,
        recent_orders,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_actor_thread(
    cfg: AccountActorConfig,
    mut ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    rx: mpsc::Receiver<ActorMessage>,
    boot_tx: mpsc::SyncSender<Result<ReconciliationReport, String>>,
) {
    let now_utc = Utc::now();
    let now_mono = Instant::now();

    let mut config_mgr = match RiskConfigManager::load_from_ledger(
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

    let mut executor = match AccountExecutor::new(ctx, config_mgr.active()) {
        Ok(e) => e,
        Err(e) => {
            let _ = boot_tx.send(Err(format!("failed to create AccountExecutor: {e}")));
            return;
        }
    };

    let mut flatten_sessions: Vec<FlattenSession> = Vec::new();
    let mut last_known_orders: HashMap<Uuid, Order> = HashMap::new();
    let mut reject_tracker = ConsecutiveRejectTracker::new(cfg.consecutive_reject_halt_threshold);
    let mut positions = PositionsSnapshot {
        net: Vec::new(),
        day: Vec::new(),
        fetched_utc: now_utc,
    };
    let mut holdings: Vec<HoldingSnapshot> = Vec::new();
    let mut margins: Option<MarginsSnapshot> = None;
    let mut held_unknown_symbols: Vec<(Exchange, String)> = Vec::new();

    // Startup WS-Buffer-First reconciliation + recover_account (E12, ADR-09, ADR-13).
    hub.start_postback_buffering();
    let initial_cache = build_snapshot_cache(
        &cfg.account_id,
        cfg.mode,
        &ledger,
        &hub,
        &positions,
        &holdings,
        margins.as_ref(),
        &held_unknown_symbols,
        now_utc,
    );
    let initial_provider = ActorStateProvider {
        cache: &initial_cache,
        hub: &hub,
    };
    let boot_res = run_reconciliation_cycle(
        true,
        adapter.as_ref(),
        &mut executor,
        &mut ledger,
        &mut flatten_sessions,
        &mut last_known_orders,
        &hub,
        &initial_provider,
        config_mgr.active(),
        now_utc,
        now_mono,
    );
    let mut last_reconciliation = match boot_res {
        Ok((report, snaps)) => {
            positions = snaps.positions;
            holdings = snaps.holdings;
            margins = snaps.margins;
            held_unknown_symbols = report.held_unknown_symbols.clone();
            let _ = boot_tx.send(Ok(report.clone()));
            report
        }
        Err(e) => {
            let _ = boot_tx.send(Err(e));
            return;
        }
    };

    let mut last_reconcile_mono = Instant::now();
    let reconcile_interval = StdDuration::from_secs(cfg.periodic_reconcile_secs.max(5));

    loop {
        match rx.recv_timeout(StdDuration::from_millis(250)) {
            Ok(ActorMessage::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(ActorMessage::Command {
                req_id,
                command,
                reply,
            }) => {
                let now_utc = Utc::now();
                let now_mono = Instant::now();
                if config_mgr.rollover_if_due(now_utc) {
                    let _ = config_mgr.save_to_ledger(&mut ledger, &cfg.account_id, now_utc);
                }
                let resp = handle_command(
                    req_id,
                    command,
                    &cfg,
                    &mut config_mgr,
                    adapter.as_ref(),
                    &mut executor,
                    &mut ledger,
                    &mut flatten_sessions,
                    &mut last_known_orders,
                    &mut reject_tracker,
                    &mut positions,
                    &mut holdings,
                    &mut margins,
                    &mut held_unknown_symbols,
                    &mut last_reconciliation,
                    &hub,
                    history_sink.as_deref(),
                    now_utc,
                    now_mono,
                );
                let _ = reply.send(resp);
            }
            Err(RecvTimeoutError::Timeout) => {
                let now_utc = Utc::now();
                let now_mono = Instant::now();

                // 1. Drain any live WS postbacks received during steady-state.
                let live_pbs = hub.drain_live_postbacks();
                if !live_pbs.is_empty() {
                    let mut pending_halt = None;
                    let mut latched_cancels = Vec::new();
                    let mut warnings = Vec::new();
                    for pb in &live_pbs {
                        apply_postback_to_ledger(
                            &cfg.account_id,
                            cfg.mode,
                            pb,
                            &mut ledger,
                            &mut last_known_orders,
                            &mut pending_halt,
                            &mut latched_cancels,
                            &mut warnings,
                            now_utc,
                        );
                    }
                    let cache = build_snapshot_cache(
                        &cfg.account_id,
                        cfg.mode,
                        &ledger,
                        &hub,
                        &positions,
                        &holdings,
                        margins.as_ref(),
                        &held_unknown_symbols,
                        now_utc,
                    );
                    let provider = ActorStateProvider {
                        cache: &cache,
                        hub: &hub,
                    };
                    for id in latched_cancels {
                        let _ = executor.submit(
                            &mut ledger,
                            ExecutionCommand::Cancel(CancelOrderCommand {
                                internal_id: id,
                                reason: "Latched cancel fired on live WS postback (ADR-08)".into(),
                                now_utc,
                            }),
                            &provider,
                            config_mgr.active(),
                            now_mono,
                        );
                    }
                    if let Some(reason) = pending_halt {
                        let last_known: Vec<Order> = last_known_orders.values().cloned().collect();
                        let _ = HaltController::trigger_halt(
                            &mut executor,
                            &mut ledger,
                            reason,
                            &last_known,
                            &positions.net,
                            &holdings,
                            now_utc,
                            now_mono,
                        );
                    }
                }

                // 2. Drain any queued orders waiting on rate capacity.
                if executor.queue_stats(now_mono).total_queued() > 0 && executor.is_recovered() {
                    let cache = build_snapshot_cache(
                        &cfg.account_id,
                        cfg.mode,
                        &ledger,
                        &hub,
                        &positions,
                        &holdings,
                        margins.as_ref(),
                        &held_unknown_symbols,
                        now_utc,
                    );
                    let provider = ActorStateProvider {
                        cache: &cache,
                        hub: &hub,
                    };
                    let batch = executor.dispatch_ready(
                        &mut ledger,
                        &provider,
                        config_mgr.active(),
                        now_utc,
                        now_mono,
                    );
                    process_dispatch_events(
                        &batch.events,
                        &mut last_known_orders,
                        &mut reject_tracker,
                        &mut executor,
                        &mut ledger,
                        &positions.net,
                        &holdings,
                        now_utc,
                        now_mono,
                    );
                }

                // 3. Periodic 60s reconciliation while open orders exist (INT-3, INT-4).
                if now_mono.duration_since(last_reconcile_mono) >= reconcile_interval {
                    let has_open = ledger
                        .load_open_orders(&cfg.account_id, cfg.mode)
                        .map(|v| !v.is_empty())
                        .unwrap_or(false);
                    if has_open {
                        let cache = build_snapshot_cache(
                            &cfg.account_id,
                            cfg.mode,
                            &ledger,
                            &hub,
                            &positions,
                            &holdings,
                            margins.as_ref(),
                            &held_unknown_symbols,
                            now_utc,
                        );
                        let provider = ActorStateProvider {
                            cache: &cache,
                            hub: &hub,
                        };
                        if let Ok((report, snaps)) = run_reconciliation_cycle(
                            false,
                            adapter.as_ref(),
                            &mut executor,
                            &mut ledger,
                            &mut flatten_sessions,
                            &mut last_known_orders,
                            &hub,
                            &provider,
                            config_mgr.active(),
                            now_utc,
                            now_mono,
                        ) {
                            positions = snaps.positions;
                            holdings = snaps.holdings;
                            margins = snaps.margins;
                            held_unknown_symbols = report.held_unknown_symbols.clone();
                            last_reconciliation = report;
                        }
                    }
                    last_reconcile_mono = now_mono;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_dispatch_events(
    events: &[ExecutionEvent],
    last_known_orders: &mut HashMap<Uuid, Order>,
    reject_tracker: &mut ConsecutiveRejectTracker,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    positions: &[PositionEntry],
    holdings: &[HoldingSnapshot],
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) {
    let mut halt_reason: Option<HaltReason> = None;
    for ev in events {
        match ev {
            ExecutionEvent::Acknowledged {
                internal_id, order, ..
            } => {
                reject_tracker.record_accepted();
                last_known_orders.insert(*internal_id, (**order).clone());
            }
            ExecutionEvent::Rejected {
                internal_id, order, ..
            } => {
                last_known_orders.insert(*internal_id, (**order).clone());
                if let Some(reason) = reject_tracker.record_rejection() {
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
                last_known_orders.insert(*internal_id, (**order).clone());
            }
            ExecutionEvent::RateLimitedWaiting { .. } => {}
        }
    }
    if let Some(reason) = halt_reason {
        let last_known: Vec<Order> = last_known_orders.values().cloned().collect();
        let _ = HaltController::trigger_halt(
            executor,
            ledger,
            reason,
            &last_known,
            positions,
            holdings,
            now_utc,
            now_mono,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_command(
    req_id: String,
    command: IpcCommand,
    cfg: &AccountActorConfig,
    config_mgr: &mut RiskConfigManager,
    adapter: &dyn BrokerAdapter,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    flatten_sessions: &mut Vec<FlattenSession>,
    last_known_orders: &mut HashMap<Uuid, Order>,
    reject_tracker: &mut ConsecutiveRejectTracker,
    positions: &mut PositionsSnapshot,
    holdings: &mut Vec<HoldingSnapshot>,
    margins: &mut Option<MarginsSnapshot>,
    held_unknown_symbols: &mut Vec<(Exchange, String)>,
    last_reconciliation: &mut ReconciliationReport,
    hub: &MarketHub,
    history_sink: Option<&OffPathHistorySink>,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> IpcResponse {
    match command {
        IpcCommand::SessionStatus { .. } => {
            let session = adapter.session_info(now_utc);
            IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "account_id": cfg.account_id,
                    "mode": cfg.mode,
                    "adapter_kind": adapter.kind(),
                    "session": session,
                    "executor_recovered": executor.is_recovered(),
                }),
            )
        }
        IpcCommand::SessionLogout { .. } => IpcResponse::ok(
            req_id,
            serde_json::json!({
                "account_id": cfg.account_id,
                "mode": cfg.mode,
                "message": "Session logout acknowledged; clear Keychain token via om-core session manager before next live login.",
            }),
        ),
        IpcCommand::SessionPremarket { .. } | IpcCommand::Doctor { .. } => {
            let is_doctor = matches!(command, IpcCommand::Doctor { .. });
            let session = adapter.session_info(now_utc);
            let margins_res = adapter.fetch_margins(now_utc);
            if let Ok(ref m) = margins_res {
                *margins = Some(m.clone());
            }
            let feed_healthy = hub.is_feed_healthy(now_utc, now_mono);
            let feed_status = hub.feed_health(now_utc, now_mono);
            let premarket = run_premarket_checks(&PreMarketInputs {
                now_utc,
                mode: cfg.mode,
                config: config_mgr.active(),
                session: &session,
                observed_egress_ip: cfg.observed_egress_ip.as_deref(),
                registered_static_ips: &cfg.registered_static_ips,
                clock_measurement: cfg.clock_measurement,
                instrument_master_valid_date: hub.instrument_valid_date(),
                instrument_diff: None,
                instrument_conflicting_duplicates: &[],
                calendar: Some(&cfg.calendar),
                feed_healthy,
                margins: margins_res.as_ref(),
            });
            if !is_doctor {
                return IpcResponse::ok(req_id, serde_json::json!(premarket));
            }
            let audit_verify = ledger.verify_audit_chain();
            let audit_json = match &audit_verify {
                Ok(v) => serde_json::json!({
                    "ok": true,
                    "entries_checked": v.entries_checked,
                    "latest_seq": v.latest_seq,
                }),
                Err(e) => serde_json::json!({
                    "ok": false,
                    "error": e.to_string(),
                }),
            };
            let is_halted = ledger.is_account_halted(&cfg.account_id).unwrap_or(true);
            let history_health = history_sink.map(OffPathHistorySink::health);
            let stale_tokens = hub.stale_tokens(now_utc, now_mono);
            IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "account_id": cfg.account_id,
                    "mode": cfg.mode,
                    "is_halted": is_halted,
                    "executor_recovered": executor.is_recovered(),
                    "premarket": premarket,
                    "audit_chain": audit_json,
                    "feed_health": feed_status,
                    "stale_token_count": stale_tokens.len(),
                    "queue_stats": executor.queue_stats(now_mono),
                    "history_sink": history_health,
                    "last_reconciliation": last_reconciliation,
                }),
            )
        }
        IpcCommand::Positions { .. } => match adapter.fetch_positions(now_utc) {
            Ok(res) => {
                *positions = res.positions.clone();
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": cfg.account_id,
                        "mode": cfg.mode,
                        "net": res.positions.net,
                        "day": res.positions.day,
                        "unsupported_count": res.unsupported.len(),
                    }),
                )
            }
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_broker_error(&e),
                "POSITIONS_FETCH_FAILED",
                e.to_string(),
                None,
            ),
        },
        IpcCommand::Holdings { .. } => match adapter.fetch_holdings() {
            Ok(batch) => {
                *holdings = batch.items.clone();
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": cfg.account_id,
                        "mode": cfg.mode,
                        "holdings": batch.items,
                        "unsupported_count": batch.unsupported.len(),
                    }),
                )
            }
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_broker_error(&e),
                "HOLDINGS_FETCH_FAILED",
                e.to_string(),
                None,
            ),
        },
        IpcCommand::Funds { .. } => match adapter.fetch_margins(now_utc) {
            Ok(m) => {
                *margins = Some(m.clone());
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": cfg.account_id,
                        "mode": cfg.mode,
                        "margins": m,
                    }),
                )
            }
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_broker_error(&e),
                "FUNDS_FETCH_FAILED",
                e.to_string(),
                None,
            ),
        },
        IpcCommand::OrderList {
            open_only, limit, ..
        } => {
            let res = if open_only {
                ledger.load_open_orders(&cfg.account_id, cfg.mode)
            } else {
                ledger.list_orders_for_account(&cfg.account_id, cfg.mode, limit)
            };
            match res {
                Ok(orders) => IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": cfg.account_id,
                        "mode": cfg.mode,
                        "open_only": open_only,
                        "count": orders.len(),
                        "orders": orders,
                    }),
                ),
                Err(e) => IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "ORDER_LIST_FAILED",
                    e.to_string(),
                    None,
                ),
            }
        }
        IpcCommand::OrderShow { internal_id, .. } => {
            match ledger.find_by_internal_id(internal_id) {
                Ok(Some(order)) if order.account_id == cfg.account_id && order.mode == cfg.mode => {
                    IpcResponse::ok(req_id, serde_json::json!({ "order": order }))
                }
                Ok(_) => IpcResponse::err(
                    req_id,
                    exit_codes::INVALID_INPUT,
                    "ORDER_NOT_FOUND",
                    format!(
                        "order {internal_id} not found for account {}",
                        cfg.account_id
                    ),
                    None,
                ),
                Err(e) => IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "ORDER_SHOW_FAILED",
                    e.to_string(),
                    None,
                ),
            }
        }
        IpcCommand::OrderPlace(params) => handle_order_place(
            req_id,
            *params,
            cfg,
            config_mgr.active(),
            adapter,
            executor,
            ledger,
            last_known_orders,
            reject_tracker,
            positions,
            holdings,
            margins,
            held_unknown_symbols,
            hub,
            now_utc,
            now_mono,
        ),
        IpcCommand::OrderConfirmDraft {
            internal_id,
            override_note,
            ..
        } => {
            refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
            let cache = build_snapshot_cache(
                &cfg.account_id,
                cfg.mode,
                ledger,
                hub,
                positions,
                holdings,
                margins.as_ref(),
                held_unknown_symbols,
                now_utc,
            );
            let provider = ActorStateProvider { cache: &cache, hub };
            let overrides = RiskOverrides {
                confirm_limit_band: true,
                confirm_duplicate: true,
                confirm_stale_manual_limit: true,
                confirm_market_closed: true,
                confirm_mod_warn: true,
                override_note,
            };
            let cmd = ExecutionCommand::ConfirmWarningDraft {
                internal_id,
                overrides,
                now_utc,
            };
            submit_and_dispatch_command(
                req_id,
                cmd,
                config_mgr.active(),
                executor,
                ledger,
                &provider,
                last_known_orders,
                reject_tracker,
                &positions.net,
                holdings,
                now_utc,
                now_mono,
            )
        }
        IpcCommand::OrderModify(params) => handle_order_modify(
            req_id,
            *params,
            cfg,
            config_mgr.active(),
            adapter,
            executor,
            ledger,
            last_known_orders,
            positions,
            holdings,
            margins,
            held_unknown_symbols,
            hub,
            now_utc,
            now_mono,
        ),
        IpcCommand::OrderCancel {
            internal_id,
            reason,
            confirm,
            ..
        } => {
            let existing = match ledger.find_by_internal_id(internal_id) {
                Ok(Some(o)) if o.account_id == cfg.account_id && o.mode == cfg.mode => o,
                Ok(_) => {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INVALID_INPUT,
                        "ORDER_NOT_FOUND",
                        format!("order {internal_id} not found"),
                        None,
                    );
                }
                Err(e) => {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "LEDGER_ERROR",
                        e.to_string(),
                        None,
                    );
                }
            };
            if !confirm {
                return IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "preview": true,
                        "action": "cancel",
                        "confirm_required": true,
                        "order": existing,
                        "reason": reason,
                    }),
                );
            }
            let cache = build_snapshot_cache(
                &cfg.account_id,
                cfg.mode,
                ledger,
                hub,
                positions,
                holdings,
                margins.as_ref(),
                held_unknown_symbols,
                now_utc,
            );
            let provider = ActorStateProvider { cache: &cache, hub };
            let cmd = ExecutionCommand::Cancel(CancelOrderCommand {
                internal_id,
                reason,
                now_utc,
            });
            match executor.submit(ledger, cmd, &provider, config_mgr.active(), now_mono) {
                Ok(SubmissionReceipt::Withdrawn { internal_id, order }) => {
                    last_known_orders.insert(internal_id, (*order).clone());
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "status": "withdrawn",
                            "internal_id": internal_id,
                            "order": order,
                        }),
                    )
                }
                Ok(SubmissionReceipt::CancelCompleted {
                    internal_id,
                    order,
                    result,
                }) => {
                    last_known_orders.insert(internal_id, (*order).clone());
                    if result.broker_accepted || result.broker_error.is_none() {
                        IpcResponse::ok(
                            req_id,
                            serde_json::json!({
                                "status": "cancel_submitted",
                                "internal_id": internal_id,
                                "resent": result.resent,
                                "broker_accepted": result.broker_accepted,
                                "order": order,
                                "ledger_errors": result.ledger_errors,
                                "anchor_warnings": result.anchor_warnings,
                            }),
                        )
                    } else {
                        IpcResponse::err(
                            req_id,
                            exit_codes::INFRA_ERROR,
                            "CANCEL_BROKER_FAILED",
                            result
                                .broker_error
                                .unwrap_or_else(|| "cancel failed at broker".into()),
                            Some(serde_json::json!({ "internal_id": internal_id, "order": order })),
                        )
                    }
                }
                Ok(other) => IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "UNEXPECTED_RECEIPT",
                    format!("unexpected cancel receipt: {other:?}"),
                    None,
                ),
                Err(e) => IpcResponse::err(
                    req_id,
                    exit_code_for_execution_error(&e),
                    "CANCEL_FAILED",
                    e.to_string(),
                    None,
                ),
            }
        }
        IpcCommand::RiskStatus { .. } => {
            let is_halted = ledger.is_account_halted(&cfg.account_id).unwrap_or(true);
            let account = ledger.get_account(&cfg.account_id).ok().flatten();
            let active_flattens: Vec<&FlattenSession> = flatten_sessions
                .iter()
                .filter(|s| s.status == FlattenStatus::Active)
                .collect();
            IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "account_id": cfg.account_id,
                    "mode": cfg.mode,
                    "is_halted": is_halted,
                    "halt_reason": account.as_ref().and_then(|a| a.halt_reason.clone()),
                    "bod_capital": account.as_ref().map(|a| a.bod_capital),
                    "active_risk_config": config_mgr.active().risk,
                    "pending_next_day_risk_update": config_mgr.pending_next_day(),
                    "queue_stats": executor.queue_stats(now_mono),
                    "held_unknown_symbols": held_unknown_symbols,
                    "consecutive_rejects": reject_tracker.count(),
                    "active_flatten_sessions": active_flattens,
                }),
            )
        }
        IpcCommand::RiskHalt { note, .. } => {
            // Immediate Halt — zero confirmation required (STP-1, CLI-3).
            refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
            let last_known: Vec<Order> = last_known_orders.values().cloned().collect();
            let report = HaltController::trigger_halt(
                executor,
                ledger,
                HaltReason::ManualOperator { note },
                &last_known,
                &positions.net,
                holdings,
                now_utc,
                now_mono,
            );
            IpcResponse::ok(req_id, serde_json::json!(report))
        }
        IpcCommand::RiskResume { confirm, note, .. } => {
            if !confirm {
                return IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "preview": true,
                        "action": "resume",
                        "confirm_required": true,
                        "note": note,
                    }),
                );
            }
            match HaltController::resume_from_halt(ledger, &cfg.account_id, true, &note, now_utc) {
                Ok(outcome) => IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": cfg.account_id,
                        "resumed": true,
                        "note": note,
                        "write_outcome": format!("{outcome:?}"),
                    }),
                ),
                Err(e) => IpcResponse::err(
                    req_id,
                    exit_code_for_stop_error(&e),
                    "RESUME_FAILED",
                    e.to_string(),
                    None,
                ),
            }
        }
        IpcCommand::RiskFlatten {
            confirm,
            note,
            symbols,
            bounded_limit_prices,
            ..
        } => {
            refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
            let target = match symbols {
                Some(list) if !list.is_empty() => FlattenTarget::SelectedSymbols(list),
                _ => FlattenTarget::AllPositions,
            };
            if !confirm {
                let matching_positions: Vec<&PositionEntry> = positions
                    .net
                    .iter()
                    .filter(|p| p.quantity != 0 && target.matches(p.exchange, &p.tradingsymbol))
                    .collect();
                return IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "preview": true,
                        "action": "flatten",
                        "confirm_required": true,
                        "target": target,
                        "positions_to_close": matching_positions,
                    }),
                );
            }

            let pricing = match bounded_limit_prices {
                Some(prices) if !prices.is_empty() => FlattenPricing::BoundedLimit {
                    prices,
                    operator_note: note
                        .unwrap_or_else(|| "Operator confirmed bounded-limit flatten".into()),
                },
                _ => FlattenPricing::Market {
                    market_protection: MarketProtection::Auto,
                },
            };

            let last_known: Vec<Order> = last_known_orders.values().cloned().collect();
            let mut session = match FlattenSession::initiate(
                true,
                target,
                executor,
                ledger,
                &last_known,
                &positions.net,
                holdings,
                now_utc,
                now_mono,
            ) {
                Ok(s) => s,
                Err(e) => {
                    return IpcResponse::err(
                        req_id,
                        exit_code_for_stop_error(&e),
                        "FLATTEN_INITIATE_FAILED",
                        e.to_string(),
                        None,
                    );
                }
            };

            let _ = session.refresh_barriers(ledger, now_utc);
            let cache = build_snapshot_cache(
                &cfg.account_id,
                cfg.mode,
                ledger,
                hub,
                positions,
                holdings,
                margins.as_ref(),
                held_unknown_symbols,
                now_utc,
            );
            let provider = ActorStateProvider { cache: &cache, hub };
            let submit_summary = match session.submit_ready_legs(
                executor,
                ledger,
                &positions.net,
                &provider,
                config_mgr.active(),
                &pricing,
                now_utc,
                now_mono,
            ) {
                Ok(s) => s,
                Err(e) => {
                    flatten_sessions.push(session);
                    return IpcResponse::err(
                        req_id,
                        exit_code_for_stop_error(&e),
                        "FLATTEN_SUBMIT_FAILED",
                        e.to_string(),
                        None,
                    );
                }
            };

            let batch =
                executor.dispatch_ready(ledger, &provider, config_mgr.active(), now_utc, now_mono);
            process_dispatch_events(
                &batch.events,
                last_known_orders,
                reject_tracker,
                executor,
                ledger,
                &positions.net,
                holdings,
                now_utc,
                now_mono,
            );
            let apply_res = session.apply_execution_events(ledger, &batch.events, now_utc);

            // Refresh positions & verify flat state.
            refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
            let _ = session.reconcile_positions(
                executor,
                ledger,
                &positions.net,
                PositionSnapshotScope::Complete,
                now_utc,
                now_mono,
            );
            let session_json = serde_json::json!({
                "flatten_id": session.flatten_id,
                "status": session.status,
                "legs": session.legs,
                "queued_legs": submit_summary.queued_legs,
                "blocked_or_warn_legs": submit_summary.blocked_or_warn_legs,
                "still_waiting_legs": submit_summary.still_waiting_legs,
                "persist_error": apply_res.persist_error,
            });
            flatten_sessions.push(session);
            IpcResponse::ok(req_id, session_json)
        }
        IpcCommand::ReconcileNow { .. } => {
            hub.start_postback_buffering();
            let cache = build_snapshot_cache(
                &cfg.account_id,
                cfg.mode,
                ledger,
                hub,
                positions,
                holdings,
                margins.as_ref(),
                held_unknown_symbols,
                now_utc,
            );
            let provider = ActorStateProvider { cache: &cache, hub };
            match run_reconciliation_cycle(
                false,
                adapter,
                executor,
                ledger,
                flatten_sessions,
                last_known_orders,
                hub,
                &provider,
                config_mgr.active(),
                now_utc,
                now_mono,
            ) {
                Ok((report, snaps)) => {
                    *positions = snaps.positions;
                    *holdings = snaps.holdings;
                    *margins = snaps.margins;
                    *held_unknown_symbols = report.held_unknown_symbols.clone();
                    *last_reconciliation = report.clone();
                    IpcResponse::ok(req_id, serde_json::json!(report))
                }
                Err(e) => {
                    IpcResponse::err(req_id, exit_codes::INFRA_ERROR, "RECONCILE_FAILED", e, None)
                }
            }
        }
        other => IpcResponse::err(
            req_id,
            exit_codes::INVALID_INPUT,
            "UNSUPPORTED_ACTOR_COMMAND",
            format!("command {other:?} is not routed to an account actor"),
            None,
        ),
    }
}

fn refresh_broker_snapshots(
    adapter: &dyn BrokerAdapter,
    positions: &mut PositionsSnapshot,
    holdings: &mut Vec<HoldingSnapshot>,
    margins: &mut Option<MarginsSnapshot>,
    now_utc: DateTime<Utc>,
) {
    if let Ok(p) = adapter.fetch_positions(now_utc) {
        *positions = p.positions;
    }
    if let Ok(h) = adapter.fetch_holdings() {
        *holdings = h.items;
    }
    if let Ok(m) = adapter.fetch_margins(now_utc) {
        *margins = Some(m);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_order_place(
    req_id: String,
    params: PlaceOrderParams,
    cfg: &AccountActorConfig,
    active_config: &OmConfig,
    adapter: &dyn BrokerAdapter,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    last_known_orders: &mut HashMap<Uuid, Order>,
    reject_tracker: &mut ConsecutiveRejectTracker,
    positions: &mut PositionsSnapshot,
    holdings: &mut Vec<HoldingSnapshot>,
    margins: &mut Option<MarginsSnapshot>,
    held_unknown_symbols: &[(Exchange, String)],
    hub: &MarketHub,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> IpcResponse {
    // Idempotency check by (account_id, request_id) before any risk evaluation or broker call (CLI-6, ACT-2).
    if params.confirm {
        if let Some(ref rid) = params.request_id {
            if let Ok(Some(existing)) = ledger.find_by_request_id(&cfg.account_id, rid) {
                return IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "idempotent_replay": true,
                        "internal_id": existing.internal_id,
                        "order": existing,
                    }),
                );
            }
        }
    }

    refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
    let cache = build_snapshot_cache(
        &cfg.account_id,
        cfg.mode,
        ledger,
        hub,
        positions,
        holdings,
        margins.as_ref(),
        held_unknown_symbols,
        now_utc,
    );
    let provider = ActorStateProvider { cache: &cache, hub };

    let inst = hub.find_instrument(params.exchange, &params.tradingsymbol);
    let meta = hub.instrument_meta(params.exchange, &params.tradingsymbol);
    let instrument_token = inst.as_ref().map(|i| i.instrument_token).unwrap_or(0);
    let underlying = meta
        .as_ref()
        .map(|m| m.underlying.clone())
        .unwrap_or_else(|| params.tradingsymbol.clone());
    let is_option = meta.as_ref().is_some_and(|m| m.is_option);
    let contract_multiplier = meta
        .as_ref()
        .map(|m| m.contract_multiplier)
        .unwrap_or(Decimal::ONE);

    let market_snap =
        provider.market_snapshot(params.exchange, &params.tradingsymbol, now_utc, now_mono);
    let ref_price = params
        .price
        .or(params.trigger_price)
        .or(market_snap.last_price)
        .map(|p| p.as_decimal())
        .unwrap_or(Decimal::ZERO);
    let notional = Money::new(ref_price * Decimal::from(params.quantity) * contract_multiplier);
    let estimated_order_margin = match params.product {
        Product::CNC => Some(notional),
        Product::MIS => Some(Money::new(notional.as_decimal() * Decimal::new(20, 2))),
        Product::NRML => Some(Money::new(notional.as_decimal() * Decimal::new(25, 2))),
    };

    let market_protection = match params.order_type {
        OrderType::Market | OrderType::StopLossMarket => {
            Some(params.market_protection.unwrap_or(MarketProtection::Auto))
        }
        OrderType::Limit | OrderType::StopLossLimit => params.market_protection,
    };

    let overrides = if params.confirm_warnings {
        RiskOverrides {
            confirm_limit_band: true,
            confirm_duplicate: true,
            confirm_stale_manual_limit: true,
            confirm_market_closed: true,
            confirm_mod_warn: true,
            override_note: params.override_note.clone(),
        }
    } else {
        RiskOverrides {
            override_note: params.override_note.clone(),
            ..Default::default()
        }
    };

    let req = RiskEvaluationRequest {
        internal_id: Uuid::now_v7(),
        request_id: params.request_id.clone(),
        account_id: cfg.account_id.clone(),
        mode: cfg.mode,
        source: OrderSource::Cli,
        role: params.role,
        exchange: params.exchange,
        tradingsymbol: params.tradingsymbol.clone(),
        instrument_token,
        underlying,
        is_option,
        contract_multiplier,
        side: params.side,
        product: params.product,
        order_type: params.order_type,
        validity: params.validity,
        quantity: params.quantity,
        price: params.price,
        trigger_price: params.trigger_price,
        planned_stop_price: params.planned_stop_price,
        market_protection,
        estimated_order_margin,
        action: RiskAction::NewOrder,
        overrides,
        now_utc,
    };

    // Preview-only mode (`CLI-3`): evaluate Risk Gate without persisting or sending anything!
    if !params.confirm {
        let portfolio = provider.portfolio_snapshot(now_utc);
        let eval = RiskGate::evaluate(&req, &portfolio, &market_snap, active_config);
        return IpcResponse::ok(
            req_id,
            serde_json::json!({
                "preview": true,
                "confirm_required": true,
                "mode": cfg.mode,
                "exchange": params.exchange,
                "tradingsymbol": params.tradingsymbol,
                "side": params.side,
                "product": params.product,
                "order_type": params.order_type,
                "quantity": params.quantity,
                "price": params.price,
                "trigger_price": params.trigger_price,
                "market_protection": market_protection,
                "last_price": market_snap.last_price,
                "tick_freshness": market_snap.tick_freshness,
                "estimated_order_margin": estimated_order_margin,
                "risk_outcome": eval.outcome,
                "is_strictly_risk_reducing": eval.is_strictly_risk_reducing,
                "summary": eval.summary_reason(),
                "rules": eval.rules,
            }),
        );
    }

    submit_and_dispatch_command(
        req_id,
        ExecutionCommand::Place(Box::new(req)),
        active_config,
        executor,
        ledger,
        &provider,
        last_known_orders,
        reject_tracker,
        &positions.net,
        holdings,
        now_utc,
        now_mono,
    )
}

#[allow(clippy::too_many_arguments)]
fn submit_and_dispatch_command(
    req_id: String,
    cmd: ExecutionCommand,
    active_config: &OmConfig,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    provider: &dyn ExecutionStateProvider,
    last_known_orders: &mut HashMap<Uuid, Order>,
    reject_tracker: &mut ConsecutiveRejectTracker,
    positions: &[PositionEntry],
    holdings: &[HoldingSnapshot],
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> IpcResponse {
    match executor.submit(ledger, cmd, provider, active_config, now_mono) {
        Ok(SubmissionReceipt::RiskBlocked {
            internal_id,
            order,
            evaluation,
            anchor_warning,
        }) => {
            last_known_orders.insert(internal_id, (*order).clone());
            if evaluation.trigger_auto_halt {
                let last_known: Vec<Order> = last_known_orders.values().cloned().collect();
                let _ = HaltController::trigger_halt(
                    executor,
                    ledger,
                    HaltReason::DailyLossLimitBreached {
                        daily_loss: Money::ZERO,
                        limit: Money::ZERO,
                    },
                    &last_known,
                    positions,
                    holdings,
                    now_utc,
                    now_mono,
                );
            }
            IpcResponse::err(
                req_id,
                exit_codes::BLOCKED,
                "RISK_BLOCKED",
                evaluation.summary_reason(),
                Some(serde_json::json!({
                    "internal_id": internal_id,
                    "order": order,
                    "evaluation": evaluation,
                    "anchor_warning": anchor_warning,
                })),
            )
        }
        Ok(SubmissionReceipt::WarnRequiresConfirm {
            internal_id,
            order,
            evaluation,
            anchor_warning,
        }) => {
            last_known_orders.insert(internal_id, (*order).clone());
            IpcResponse::err(
                req_id,
                exit_codes::BLOCKED,
                "RISK_WARN_CONFIRM_REQUIRED",
                evaluation.summary_reason(),
                Some(serde_json::json!({
                    "draft_internal_id": internal_id,
                    "order": order,
                    "evaluation": evaluation,
                    "anchor_warning": anchor_warning,
                    "hint": format!("Re-run with `tt order confirm-draft {internal_id} --note \"...\"` to confirm."),
                })),
            )
        }
        Ok(SubmissionReceipt::Queued {
            internal_id,
            order,
            evaluation,
            admission_write_us,
            anchor_warning,
        }) => {
            last_known_orders.insert(internal_id, (*order).clone());
            let batch = executor.dispatch_ready(ledger, provider, active_config, now_utc, now_mono);
            // Process events BEFORE inspecting interruption (EXECUTION-INVARIANTS.md).
            process_dispatch_events(
                &batch.events,
                last_known_orders,
                reject_tracker,
                executor,
                ledger,
                positions,
                holdings,
                now_utc,
                now_mono,
            );

            let matching_event = batch
                .events
                .iter()
                .find(|ev| ev.internal_id() == Some(internal_id));

            match matching_event {
                Some(ExecutionEvent::Acknowledged {
                    order,
                    broker_order_id,
                    latency,
                    ledger_error,
                    anchor_warnings,
                    ..
                }) => IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "status": "acknowledged",
                        "internal_id": internal_id,
                        "broker_order_id": broker_order_id,
                        "order": order,
                        "admission_write_us": admission_write_us,
                        "latency": latency,
                        "ledger_error": ledger_error,
                        "anchor_warning": anchor_warning,
                        "anchor_warnings": anchor_warnings,
                        "risk_outcome": evaluation.outcome,
                    }),
                ),
                Some(ExecutionEvent::Rejected {
                    order,
                    plain_reason,
                    raw_reason,
                    latency,
                    ledger_error,
                    ..
                }) => IpcResponse::err(
                    req_id,
                    exit_codes::BROKER_REJECTED,
                    "BROKER_REJECTED",
                    plain_reason.clone(),
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "raw_reason": raw_reason,
                        "latency": latency,
                        "ledger_error": ledger_error,
                    })),
                ),
                Some(ExecutionEvent::RateLimitedNotAccepted {
                    order,
                    detail,
                    latency,
                    ledger_error,
                    ..
                }) => IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "BROKER_RATE_LIMITED",
                    detail.clone(),
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "latency": latency,
                        "ledger_error": ledger_error,
                    })),
                ),
                Some(ExecutionEvent::AmbiguousUnknown {
                    order,
                    detail,
                    latency,
                    ledger_error,
                    ..
                }) => IpcResponse::err(
                    req_id,
                    exit_codes::UNKNOWN_ORDER,
                    "ORDER_UNKNOWN_AMBIGUOUS",
                    detail.clone(),
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "latency": latency,
                        "ledger_error": ledger_error,
                        "warning": "Order may be live at broker; never auto-resend. Run `tt risk status` or reconcile.",
                    })),
                ),
                Some(ExecutionEvent::DroppedAtDequeue {
                    order,
                    reason,
                    ledger_error,
                    ..
                }) => IpcResponse::err(
                    req_id,
                    exit_codes::BLOCKED,
                    "DROPPED_AT_DEQUEUE",
                    format!("{reason:?}"),
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "reason": reason,
                        "ledger_error": ledger_error,
                    })),
                ),
                _ => {
                    // Still queued waiting for rate budget (will drain on next actor tick).
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "status": "queued",
                            "internal_id": internal_id,
                            "order": order,
                            "admission_write_us": admission_write_us,
                            "queued_remaining": batch.remaining,
                            "interruption": batch.interruption.map(|i| i.error.to_string()),
                        }),
                    )
                }
            }
        }
        Ok(other) => IpcResponse::err(
            req_id,
            exit_codes::INFRA_ERROR,
            "UNEXPECTED_RECEIPT",
            format!("unexpected submission receipt: {other:?}"),
            None,
        ),
        Err(e) => IpcResponse::err(
            req_id,
            exit_code_for_execution_error(&e),
            "ORDER_SUBMIT_FAILED",
            e.to_string(),
            None,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_order_modify(
    req_id: String,
    params: ModifyOrderParams,
    cfg: &AccountActorConfig,
    active_config: &OmConfig,
    adapter: &dyn BrokerAdapter,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    last_known_orders: &mut HashMap<Uuid, Order>,
    positions: &mut PositionsSnapshot,
    holdings: &mut Vec<HoldingSnapshot>,
    margins: &mut Option<MarginsSnapshot>,
    held_unknown_symbols: &[(Exchange, String)],
    hub: &MarketHub,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> IpcResponse {
    let existing = match ledger.find_by_internal_id(params.internal_id) {
        Ok(Some(o)) if o.account_id == cfg.account_id && o.mode == cfg.mode => o,
        Ok(_) => {
            return IpcResponse::err(
                req_id,
                exit_codes::INVALID_INPUT,
                "ORDER_NOT_FOUND",
                format!("order {} not found", params.internal_id),
                None,
            );
        }
        Err(e) => {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "LEDGER_ERROR",
                e.to_string(),
                None,
            );
        }
    };

    let new_order_type = params.new_order_type.unwrap_or(existing.order_type);
    let new_validity = params.new_validity.unwrap_or(existing.validity);
    let new_quantity = params.new_quantity.unwrap_or(existing.quantity);
    let new_price = params.new_price.or(existing.price);
    let new_trigger_price = params.new_trigger_price.or(existing.trigger_price);
    let new_market_protection = params.new_market_protection.or(existing.market_protection);

    if !params.confirm {
        return IpcResponse::ok(
            req_id,
            serde_json::json!({
                "preview": true,
                "action": "modify",
                "confirm_required": true,
                "internal_id": existing.internal_id,
                "current": existing,
                "proposed": {
                    "order_type": new_order_type,
                    "validity": new_validity,
                    "quantity": new_quantity,
                    "price": new_price,
                    "trigger_price": new_trigger_price,
                    "market_protection": new_market_protection,
                },
            }),
        );
    }

    refresh_broker_snapshots(adapter, positions, holdings, margins, now_utc);
    let cache = build_snapshot_cache(
        &cfg.account_id,
        cfg.mode,
        ledger,
        hub,
        positions,
        holdings,
        margins.as_ref(),
        held_unknown_symbols,
        now_utc,
    );
    let provider = ActorStateProvider { cache: &cache, hub };
    let meta = hub.instrument_meta(existing.exchange, &existing.tradingsymbol);
    let underlying = meta
        .as_ref()
        .map(|m| m.underlying.clone())
        .unwrap_or_else(|| existing.tradingsymbol.clone());
    let is_option = meta.as_ref().is_some_and(|m| m.is_option);
    let contract_multiplier = meta
        .as_ref()
        .map(|m| m.contract_multiplier)
        .unwrap_or(Decimal::ONE);

    let old_ref = existing
        .price
        .or(existing.trigger_price)
        .map(|p| p.as_decimal())
        .unwrap_or(Decimal::ZERO);
    let existing_reserved_exposure = Money::new(
        old_ref * Decimal::from(existing.max_remaining_quantity()) * contract_multiplier,
    );
    let overrides = if params.confirm_warnings {
        RiskOverrides {
            confirm_limit_band: true,
            confirm_duplicate: true,
            confirm_stale_manual_limit: true,
            confirm_market_closed: true,
            confirm_mod_warn: true,
            override_note: params.override_note,
        }
    } else {
        RiskOverrides {
            override_note: params.override_note,
            ..Default::default()
        }
    };

    let cmd = ExecutionCommand::Replace(Box::new(ReplaceOrderCommand {
        internal_id: existing.internal_id,
        underlying,
        is_option,
        contract_multiplier,
        new_order_type,
        new_validity,
        new_quantity,
        new_price,
        new_trigger_price,
        new_market_protection,
        estimated_new_margin: None,
        existing_reserved_exposure,
        existing_reserved_margin: Money::ZERO,
        overrides,
        now_utc,
    }));

    match executor.submit(ledger, cmd, &provider, active_config, now_mono) {
        Ok(SubmissionReceipt::ReplaceCompleted {
            internal_id,
            order,
            evaluation,
            outcome,
            ledger_error,
        }) => {
            last_known_orders.insert(internal_id, (*order).clone());
            match outcome {
                om_risk::ReplaceOutcome::Accepted => IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "status": "replace_accepted",
                        "internal_id": internal_id,
                        "order": order,
                        "risk_outcome": evaluation.outcome,
                        "ledger_error": ledger_error,
                    }),
                ),
                om_risk::ReplaceOutcome::Rejected { error } => IpcResponse::err(
                    req_id,
                    exit_codes::BROKER_REJECTED,
                    "REPLACE_REJECTED",
                    error,
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "ledger_error": ledger_error,
                    })),
                ),
                om_risk::ReplaceOutcome::Ambiguous { error } => IpcResponse::err(
                    req_id,
                    exit_codes::UNKNOWN_ORDER,
                    "REPLACE_AMBIGUOUS",
                    error,
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "ledger_error": ledger_error,
                    })),
                ),
            }
        }
        Ok(SubmissionReceipt::RiskBlocked {
            internal_id,
            order,
            evaluation,
            ..
        }) => IpcResponse::err(
            req_id,
            exit_codes::BLOCKED,
            "RISK_BLOCKED",
            evaluation.summary_reason(),
            Some(serde_json::json!({
                "internal_id": internal_id,
                "order": order,
                "evaluation": evaluation,
            })),
        ),
        Ok(SubmissionReceipt::WarnRequiresConfirm {
            internal_id,
            order,
            evaluation,
            ..
        }) => IpcResponse::err(
            req_id,
            exit_codes::BLOCKED,
            "RISK_WARN_CONFIRM_REQUIRED",
            evaluation.summary_reason(),
            Some(serde_json::json!({
                "internal_id": internal_id,
                "order": order,
                "evaluation": evaluation,
            })),
        ),
        Ok(other) => IpcResponse::err(
            req_id,
            exit_codes::INFRA_ERROR,
            "UNEXPECTED_RECEIPT",
            format!("unexpected modify receipt: {other:?}"),
            None,
        ),
        Err(e) => IpcResponse::err(
            req_id,
            exit_code_for_execution_error(&e),
            "MODIFY_FAILED",
            e.to_string(),
            None,
        ),
    }
}

/// Parses a `BOUNDED_LIMIT` CLI specification (`"EXCHANGE:SYMBOL=PRICE"` or `"EXCHANGE:SYMBOL:PRODUCT=PRICE"`).
pub fn parse_bounded_limit_entries(raw: &[String]) -> Result<BTreeMap<String, Price>, String> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let Some((key, val)) = entry.split_once('=') else {
            return Err(format!(
                "invalid --limit entry '{entry}': expected EXCHANGE:SYMBOL=PRICE or EXCHANGE:SYMBOL:PRODUCT=PRICE"
            ));
        };
        let price = Price::from_str_exact(val.trim())
            .map_err(|e| format!("invalid price in --limit '{entry}': {e}"))?;
        map.insert(key.trim().to_ascii_uppercase(), price);
    }
    Ok(map)
}
