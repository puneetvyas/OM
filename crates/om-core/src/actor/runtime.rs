//! One account's state and the work its thread repeats.

use super::broker_view::BrokerView;
use super::lock_state::TradingLockState;
use super::mailbox::{CloseOnExit, Mailbox, Next};
use super::pnl::{loss_limit, AccountPnl};
use super::schedule::{FollowUp, ReconcileSchedule};
use super::snapshot::{AccountSnapshot, NoRiskState};
use super::AccountActorConfig;
use crate::clock::Now;
use crate::history_sink::OffPathHistorySink;
use crate::market_data::MarketHub;
use crate::reconciler::{
    reconcile, KnownOrders, Merge, MergeFindings, ReconcileContext, ReconcileError,
    ReconciliationReport,
};
use om_broker::{BrokerAdapter, BrokerError, BrokerExecutionUpdate, SubscriptionPriority};
use om_domain::Exchange;
use om_risk::{
    AccountExecutionContext, AccountExecutor, CancelOrderCommand, ConsecutiveRejectTracker,
    DispatchBatch, ExecutionCommand, ExecutionError, ExecutionEvent, FlattenSession,
    HaltController, HaltReason, HaltReport, RiskConfigManager, SubmissionReceipt,
};
use om_storage::{Ledger, StorageError};
use std::collections::BTreeMap;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Parts an account's thread is built from.
pub(super) struct AccountParts {
    pub(super) cfg: AccountActorConfig,
    pub(super) ledger: Ledger,
    pub(super) adapter: Arc<dyn BrokerAdapter>,
    pub(super) hub: Arc<MarketHub>,
    pub(super) history_sink: Option<Arc<OffPathHistorySink>>,
}

/// Everything one account owns. Used by one thread only.
pub(super) struct AccountRuntime<'a> {
    pub(super) cfg: AccountActorConfig,
    pub(super) config_mgr: RiskConfigManager,
    pub(super) adapter: &'a dyn BrokerAdapter,
    pub(super) executor: AccountExecutor<'a>,
    pub(super) ledger: Ledger,
    pub(super) hub: Arc<MarketHub>,
    pub(super) history_sink: Option<Arc<OffPathHistorySink>>,
    pub(super) view: BrokerView,
    /// Unfinished Flatten sessions. Each saves itself to the ledger.
    pub(super) flatten_sessions: Vec<FlattenSession>,
    pub(super) flatten_error: Option<String>,
    pub(super) known_orders: KnownOrders,
    pub(super) reject_tracker: ConsecutiveRejectTracker,
    pub(super) held_unknown_symbols: Vec<(Exchange, String)>,
    /// Position differences the operator accepted by resuming, by instrument.
    pub(super) accepted_differences: BTreeMap<String, i64>,
    /// IST date (`YYYY-MM-DD`) to which `accepted_differences` apply (`X1-3`).
    pub(super) accepted_differences_date: String,
    /// True when a prune/rollover DB write failed and must be retried on the next cycle (`X1-3`).
    pub(super) accepted_differences_dirty: bool,
    pub(super) trading_lock: TradingLockState,
    /// True when persisting an idle-lock transition failed and must be retried (`X1-5`).
    pub(super) trading_lock_dirty: bool,
    pub(super) last_reconciliation: ReconciliationReport,
    pub(super) last_reconcile_error: Option<String>,
    /// Problems met in background work since the last reconciliation, newest last.
    pub(super) recent_warnings: Vec<String>,
    mailbox: Arc<Mailbox>,
    reconcile_schedule: ReconcileSchedule,
    position_reads: FollowUp,
    pub(super) flatten_steps: FollowUp,
}

/// Reserved sentinel key persisted alongside `accepted_position_diffs` ONLY on a clean shutdown
/// with zero pending prune failures (`X1-3`). Removed immediately while a session is active so an
/// unclean exit or failed prune fails closed on next startup.
const ACCEPTED_DIFFS_CLEAN_SENTINEL: &str = "__SESSION_CLEAN__";

const MAX_RECENT_WARNINGS: usize = 20;

/// Longest pause between steps of an unfinished Flatten when nothing is reported.
const FLATTEN_INTERVAL: Duration = Duration::from_secs(1);

impl AccountRuntime<'_> {
    pub(super) fn mailbox(&self) -> Arc<Mailbox> {
        Arc::clone(&self.mailbox)
    }

    pub(super) fn halt_waiting(&self) -> bool {
        self.mailbox.halt_waiting()
    }

    pub(super) fn now(&self) -> Now {
        Now::read_with(self.cfg.wall_clock.as_ref())
    }

    pub(super) fn today_ist_date(&self, now: Now) -> String {
        now.utc
            .with_timezone(&om_broker::ist_offset())
            .date_naive()
            .to_string()
    }

    /// Runs everything that is due. Called after every command and at least once per tick
    /// interval, so a stream of commands cannot starve it.
    fn tick(&mut self) {
        let now = self.now();
        if self.config_mgr.rollover_if_due(now.utc) {
            let saved =
                self.config_mgr
                    .save_to_ledger(&mut self.ledger, &self.cfg.account_id, now.utc);
            if let Err(e) = saved {
                self.warn(format!("cannot save today's risk limits: {e}"));
            }
        }
        self.absorb_broker_updates();
        self.follow_up_on_news();
        // Check idle trading lock BEFORE dispatching queued entries so an expired idle timer
        // withdraws queued entries instead of sending them (`X1-6`, `SEC-2`).
        self.check_idle_lock();
        self.dispatch_queue();
        self.halt_on_daily_loss();
        self.reconcile_if_due();
    }

    /// Transitions the idle trading lock when monotonic inactivity exceeds the configured window (`SEC-2`).
    pub(super) fn check_idle_lock(&mut self) {
        let now = self.now();
        let transitioned = self.trading_lock.check_idle(now.mono, now.utc);
        if transitioned || (self.trading_lock_dirty && self.trading_lock.is_locked()) {
            let reason = self
                .trading_lock
                .reason()
                .unwrap_or("idle timeout")
                .to_string();
            if transitioned {
                let withdrawn = self.executor.withdraw_queued_entries_on_lock(
                    &mut self.ledger,
                    &reason,
                    now.utc,
                );
                for ord in withdrawn {
                    self.known_orders.record(&ord);
                }
            }
            match self.ledger.save_trading_lock_state(
                &self.cfg.account_id,
                self.cfg.mode,
                true,
                self.trading_lock.reason(),
                self.trading_lock.status().locked_utc,
                Some(&reason),
                now.utc,
            ) {
                Ok(_) => self.trading_lock_dirty = false,
                Err(e) => {
                    self.trading_lock_dirty = true;
                    self.warn(format!("cannot persist idle trading lock: {e}"));
                }
            }
        }
    }

    pub(super) fn warn(&mut self, warning: String) {
        if self.recent_warnings.last() == Some(&warning) {
            return;
        }
        if self.recent_warnings.len() == MAX_RECENT_WARNINGS {
            self.recent_warnings.remove(0);
        }
        self.recent_warnings.push(warning);
    }

    // --- Broker news ---

    /// Writes fills and closures reported since the last call into the ledger, whether they came
    /// over the WebSocket or from the adapter itself.
    pub(super) fn absorb_broker_updates(&mut self) {
        let mut updates = self.adapter.drain_execution_updates();
        let postbacks = self.hub.drain_live_postbacks();
        updates.extend(postbacks.into_iter().map(BrokerExecutionUpdate::from));
        if updates.is_empty() {
            return;
        }
        self.position_reads.request();
        self.flatten_steps.request();

        let now_utc = self.now().utc;
        let mut merge = Merge::new(
            &self.cfg.account_id,
            self.cfg.mode,
            &mut self.ledger,
            &mut self.known_orders,
            now_utc,
        );
        for update in &updates {
            merge.apply_update(update);
        }
        let MergeFindings {
            halt,
            cancels_to_send,
            warnings,
            ..
        } = merge.finish();
        for warning in warnings {
            self.warn(warning);
        }
        for id in cancels_to_send {
            let reason = "cancel requested before the broker order ID was known";
            if let Err(e) = self.cancel(id, reason.into()) {
                self.warn(format!("cannot send waiting cancel for {id}: {e}"));
            }
        }
        if let Some(reason) = halt {
            self.halt(reason);
        }
    }

    /// Re-reads positions after broker news and moves Flatten sessions on. The two keep separate
    /// time, so a client that polls positions cannot hold up a Flatten.
    fn follow_up_on_news(&mut self) {
        if self.halt_waiting() {
            return;
        }
        let now = Instant::now();
        if !self.flatten_sessions.is_empty()
            && self.flatten_steps.is_due_within(FLATTEN_INTERVAL, now)
        {
            self.advance_flattens();
            self.forget_finished_flattens();
        } else if self.position_reads.is_due(now) {
            if let Err(e) = self.read_positions() {
                self.warn(format!("cannot read positions: {e}"));
            }
        }
    }

    pub(super) fn read_positions(
        &mut self,
    ) -> Result<om_broker::PositionsFetchResult, BrokerError> {
        let now_utc = self.now().utc;
        let result = self.view.read_positions(self.adapter, now_utc);
        match &result {
            Ok(_) => self.positions_were_read(),
            Err(_) => self.position_reads.failed(Instant::now()),
        }
        result
    }

    /// Call after any successful position read.
    pub(super) fn positions_were_read(&mut self) {
        self.position_reads.succeeded(Instant::now());
        for p in self.view.positions().iter().filter(|p| p.quantity != 0) {
            self.hub.subscribe(
                p.exchange,
                &p.tradingsymbol,
                SubscriptionPriority::OpenPositionOrOrder,
            );
        }
    }

    // --- Orders ---

    pub(super) fn snapshot(&self, now: Now) -> Result<AccountSnapshot, StorageError> {
        AccountSnapshot::build(
            &self.cfg,
            &self.config_mgr.active().risk,
            &self.ledger,
            &self.view,
            &self.held_unknown_symbols,
            &self.hub,
            now,
        )
    }

    /// Submits a command that the Risk Gate judges.
    pub(super) fn submit(
        &mut self,
        command: ExecutionCommand,
        now: Now,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let snapshot = self.snapshot(now)?;
        self.executor.submit(
            &mut self.ledger,
            command,
            &snapshot,
            self.config_mgr.active(),
            now.mono,
        )
    }

    /// Cancels an order. Works while halted, before recovery and with an unreadable portfolio.
    pub(super) fn cancel(
        &mut self,
        internal_id: Uuid,
        reason: String,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let now = self.now();
        let receipt = self.executor.submit(
            &mut self.ledger,
            ExecutionCommand::Cancel(CancelOrderCommand {
                internal_id,
                reason,
                now_utc: now.utc,
            }),
            &NoRiskState,
            self.config_mgr.active(),
            now.mono,
        )?;
        if let SubmissionReceipt::Withdrawn { order, .. }
        | SubmissionReceipt::CancelCompleted { order, .. } = &receipt
        {
            self.known_orders.record(order);
        }
        Ok(receipt)
    }

    /// Sends queued orders that have rate capacity, and acts on the results.
    ///
    /// Sends nothing while a Halt is waiting or the latest position read failed. Queued orders
    /// expire by themselves, so holding them back is safe.
    pub(super) fn dispatch_queue(&mut self) -> Option<DispatchBatch> {
        let now = self.now();
        if self.executor.queue_stats(now.mono).total_queued() == 0
            || !self.executor.is_recovered()
            || self.halt_waiting()
            || !self.view.positions_current()
        {
            return None;
        }
        // Enforce the active trading lock at EVERY dispatch — including RiskCheck orders recovered
        // after a restart under a persisted lock — withdrawing queued Entry orders while leaving
        // strictly risk-reducing Exits and Flatten legs free to dispatch (`X1-6`, `SEC-2`).
        if self.trading_lock.is_locked() {
            let reason = self
                .trading_lock
                .reason()
                .unwrap_or("trading is locked")
                .to_string();
            let withdrawn =
                self.executor
                    .withdraw_queued_entries_on_lock(&mut self.ledger, &reason, now.utc);
            for ord in withdrawn {
                self.known_orders.record(&ord);
            }
            if self.executor.queue_stats(now.mono).total_queued() == 0 {
                return None;
            }
        }
        let snapshot = match self.snapshot(now) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                self.warn(format!("cannot send queued orders: {e}"));
                return None;
            }
        };
        let batch = self.executor.dispatch_ready(
            &mut self.ledger,
            &snapshot,
            self.config_mgr.active(),
            now.utc,
            now.mono,
        );
        self.handle_dispatch_events(&batch.events);
        Some(batch)
    }

    /// Every dispatch goes through here, because any of them can send a Flatten's close.
    fn handle_dispatch_events(&mut self, events: &[ExecutionEvent]) {
        let mut halt = None;
        for event in events {
            match event {
                ExecutionEvent::Acknowledged { order, .. } => {
                    self.reject_tracker.record_accepted();
                    self.known_orders.record(order);
                }
                ExecutionEvent::Rejected { order, .. } => {
                    self.known_orders.record(order);
                    let limit = self
                        .config_mgr
                        .active()
                        .risk
                        .consecutive_reject_halt_threshold;
                    halt = self.reject_tracker.record_rejection(limit).or(halt);
                }
                ExecutionEvent::RateLimitedNotAccepted { order, .. }
                | ExecutionEvent::AmbiguousUnknown { order, .. }
                | ExecutionEvent::DroppedAtDequeue { order, .. } => {
                    self.known_orders.record(order);
                }
                ExecutionEvent::RateLimitedWaiting { .. } => {}
            }
        }
        let now_utc = self.now().utc;
        for session in &mut self.flatten_sessions {
            let result = session.apply_execution_events(&mut self.ledger, events, now_utc);
            if let Some(e) = result.persist_error {
                self.flatten_error = Some(format!("cannot save Flatten progress: {e}"));
            }
        }
        if let Some(reason) = halt {
            self.halt(reason);
        }
    }

    // --- Protection ---

    /// Halts at once using what is already known. Never waits for a broker read.
    pub(super) fn halt(&mut self, reason: HaltReason) -> HaltReport {
        let now = self.now();
        HaltController::trigger_halt(
            &mut self.executor,
            &mut self.ledger,
            reason,
            &self.known_orders.to_vec(),
            self.view.positions(),
            self.view.holdings(),
            now.utc,
            now.mono,
        )
    }

    pub(super) fn is_halted(&self) -> bool {
        // An unreadable flag counts as halted.
        self.ledger
            .is_account_halted(&self.cfg.account_id)
            .unwrap_or(true)
    }

    /// Reason for a daily loss halt, worded from current figures, and whether the limit is broken.
    pub(super) fn daily_loss(&self) -> Result<(HaltReason, bool), StorageError> {
        let capital = self
            .ledger
            .get_account(&self.cfg.account_id)?
            .map_or(om_domain::Money::ZERO, |a| a.bod_capital);
        let limit = loss_limit(
            capital,
            self.config_mgr.active().risk.max_daily_loss_pct_capital,
        );
        let pnl = AccountPnl::measure(self.view.positions(), &self.hub);
        Ok((pnl.loss_halt_reason(limit), pnl.breaches(limit)))
    }

    /// Halts when losses pass the daily limit, even if nobody is placing orders (`RSK-4`).
    fn halt_on_daily_loss(&mut self) {
        if self.is_halted() {
            return;
        }
        match self.daily_loss() {
            Ok((reason, true)) => {
                self.halt(reason);
            }
            Ok((_, false)) => {}
            Err(e) => self.warn(format!("cannot check the daily loss limit: {e}")),
        }
    }

    // --- Reconciliation ---

    fn reconcile_if_due(&mut self) {
        let epoch = self.hub.connection_epoch();
        if !self.halt_waiting() && self.reconcile_schedule.is_due(epoch, Instant::now()) {
            // The result is kept for `tt doctor`.
            let _ = self.reconcile(false);
        }
    }

    pub(super) fn reconcile(
        &mut self,
        is_startup: bool,
    ) -> Result<ReconciliationReport, ReconcileError> {
        self.reconcile_schedule
            .attempting(self.hub.connection_epoch());
        let result = self.run_reconciliation(is_startup);
        let now = Instant::now();
        match &result {
            Ok(report) => {
                self.reconcile_schedule.succeeded(now);
                self.held_unknown_symbols = report.held_unknown_symbols.clone();
                self.last_reconciliation = report.clone();
                self.last_reconcile_error = None;
                self.recent_warnings.clear();
                self.forget_finished_flattens();
                self.positions_were_read();
            }
            Err(ReconcileError::Interrupted) => self.reconcile_schedule.interrupted(now),
            Err(ReconcileError::Failed(e)) => {
                self.reconcile_schedule.failed(now);
                self.last_reconcile_error = Some(e.clone());
            }
        }
        result
    }

    fn run_reconciliation(
        &mut self,
        is_startup: bool,
    ) -> Result<ReconciliationReport, ReconcileError> {
        let now = self.now();
        if is_startup && self.view.margins().is_none() && !self.halt_waiting() {
            let _ = self.view.read_margins(self.adapter, now.utc);
        }
        let snapshot = self
            .snapshot(now)
            .map_err(|e| ReconcileError::Failed(format!("cannot read the ledger: {e}")))?;
        let mailbox = &self.mailbox;
        let (report, state) = reconcile(
            ReconcileContext {
                adapter: self.adapter,
                executor: &mut self.executor,
                ledger: &mut self.ledger,
                flatten_sessions: &mut self.flatten_sessions,
                known_orders: &mut self.known_orders,
                accepted_differences: &mut self.accepted_differences,
                accepted_differences_date: &mut self.accepted_differences_date,
                accepted_differences_dirty: &mut self.accepted_differences_dirty,
                hub: &self.hub,
                state: &snapshot,
                config: self.config_mgr.active(),
                now_utc: now.utc,
                now_mono: now.mono,
                halt_waiting: &|| mailbox.halt_waiting(),
            },
            is_startup,
        )?;
        self.view.replace_with(state);
        Ok(report)
    }
}

/// Body of an account's thread: reconcile, report the result, then serve commands until shutdown.
pub(super) fn run_account_thread(
    parts: AccountParts,
    mailbox: Arc<Mailbox>,
    started: SyncSender<Result<ReconciliationReport, String>>,
) {
    let _close_on_exit = CloseOnExit(Arc::clone(&mailbox));
    let adapter = Arc::clone(&parts.adapter);
    let tick_interval = Duration::from_millis(parts.cfg.tick_interval_ms.clamp(5, 250));

    let mut runtime = match build_runtime(parts, adapter.as_ref(), Arc::clone(&mailbox)) {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    let first = runtime.reconcile(true).map_err(|e| e.to_string());
    let may_serve = first.is_ok();
    let _ = started.send(first);
    if !may_serve {
        return;
    }

    let mut next_tick = Instant::now() + tick_interval;
    loop {
        match mailbox.next(next_tick) {
            Next::Shutdown => {
                runtime.persist_clean_shutdown_state();
                break;
            }
            Next::Message(envelope) => runtime.answer(*envelope),
            Next::Internal(event) => runtime.handle_internal(event),
            Next::DeadlineReached => {}
        }
        runtime.tick();
        next_tick = Instant::now() + tick_interval;
    }
}

impl AccountRuntime<'_> {
    /// Seals `accepted_position_diffs` with the clean-shutdown sentinel on graceful exit ONLY when
    /// no prune/rollover DB write failed during this session (`X1-3`).
    fn persist_clean_shutdown_state(&mut self) {
        if self.accepted_differences_dirty || self.accepted_differences.is_empty() {
            return;
        }
        let now = self.now();
        let today_ist = self.today_ist_date(now);
        if self.accepted_differences_date != today_ist {
            return;
        }
        let mut with_sentinel = self.accepted_differences.clone();
        with_sentinel.insert(ACCEPTED_DIFFS_CLEAN_SENTINEL.to_string(), 1);
        let _ = self.ledger.save_accepted_position_diffs(
            &self.cfg.account_id,
            self.cfg.mode,
            &with_sentinel,
            &today_ist,
            "clean_shutdown_accepted_diffs",
            now.utc,
        );
    }
}

fn build_runtime<'a>(
    parts: AccountParts,
    adapter: &'a dyn BrokerAdapter,
    mailbox: Arc<Mailbox>,
) -> Result<AccountRuntime<'a>, String> {
    let AccountParts {
        cfg,
        mut ledger,
        hub,
        history_sink,
        ..
    } = parts;
    let now = Now::read_with(cfg.wall_clock.as_ref());
    let config_mgr = RiskConfigManager::load_from_ledger(
        cfg.base_config.clone(),
        &ledger,
        &cfg.account_id,
        now.utc,
    )
    .map_err(|e| format!("cannot load risk limits: {e}"))?;
    let context = AccountExecutionContext::new(&cfg.account_id, cfg.mode, adapter, now.utc)
        .map_err(|e| format!("cannot bind account to broker: {e}"))?;
    let executor = AccountExecutor::new(context, config_mgr.active())
        .map_err(|e| format!("cannot create executor: {e}"))?;
    let today_ist = now
        .utc
        .with_timezone(&om_broker::ist_offset())
        .date_naive()
        .to_string();
    // Only trust persisted accepted differences if the prior session recorded a clean shutdown
    // sentinel for today's IST date (`X1-3`). Immediately strip the sentinel in DB while this
    // session is live so any failed prune or crash fails closed on the next restart.
    let mut loaded_diffs = ledger
        .load_accepted_position_diffs(&cfg.account_id, cfg.mode, &today_ist)
        .map_err(|e| format!("cannot load accepted position differences: {e}"))?;
    let clean_prior = loaded_diffs.remove(ACCEPTED_DIFFS_CLEAN_SENTINEL) == Some(1);
    let accepted_differences = if clean_prior {
        // Require the sentinel-clear transaction to succeed before trusting loaded acceptances
        // (`X1-3`, `C4-3`): if the sentinel cannot be cleared, fail startup closed rather than
        // leaving an obsolete clean sentinel in SQLite!
        ledger
            .save_accepted_position_diffs(
                &cfg.account_id,
                cfg.mode,
                &loaded_diffs,
                &today_ist,
                "session_active_clear_clean_sentinel",
                now.utc,
            )
            .map_err(|e| format!("cannot clear clean-shutdown accepted-diff sentinel: {e}"))?;
        loaded_diffs
    } else {
        BTreeMap::new()
    };
    let reconcile_interval = Duration::from_secs(cfg.periodic_reconcile_secs.max(1));
    let trading_lock = match ledger
        .load_trading_lock_state(&cfg.account_id, cfg.mode)
        .map_err(|e| format!("cannot load trading lock state: {e}"))?
    {
        Some(row) => {
            // Fail closed across restarts (`X1-5`): if the persisted row is unlocked but the idle
            // window has already elapsed since its `updated_utc` (or wall clock rolled backwards),
            // start locked even if a prior idle-lock write failed before shutdown.
            let elapsed_secs = (now.utc - row.updated_utc).num_seconds();
            let idle_expired = !row.is_locked
                && (elapsed_secs < 0 || (elapsed_secs as u64) >= cfg.idle_lock_timeout_secs.max(1));
            if idle_expired {
                TradingLockState::from_persisted(
                    cfg.idle_lock_timeout_secs,
                    now.mono,
                    true,
                    Some(format!(
                        "auto-locked on startup: idle timeout ({}s) elapsed since last recorded unlock",
                        cfg.idle_lock_timeout_secs
                    )),
                    Some(now.utc),
                )
            } else {
                TradingLockState::from_persisted(
                    cfg.idle_lock_timeout_secs,
                    now.mono,
                    row.is_locked,
                    row.reason,
                    row.locked_utc,
                )
            }
        }
        None => {
            // Establish a durable initial authorization timestamp BEFORE enabling trading so
            // even if the very first idle-lock write fails before restart, startup enforces the
            // elapsed idle timeout fail-closed (`X1-5`).
            match ledger.save_trading_lock_state(
                &cfg.account_id,
                cfg.mode,
                false,
                None,
                None,
                Some("initial_session_authorization"),
                now.utc,
            ) {
                Ok(_) => TradingLockState::new(cfg.idle_lock_timeout_secs, now.mono),
                Err(_) => TradingLockState::from_persisted(
                    cfg.idle_lock_timeout_secs,
                    now.mono,
                    true,
                    Some("auto-locked: could not persist initial trading authorization".into()),
                    Some(now.utc),
                ),
            }
        }
    };
    Ok(AccountRuntime {
        config_mgr,
        adapter,
        executor,
        ledger,
        hub,
        history_sink,
        view: BrokerView::empty(),
        flatten_sessions: Vec::new(),
        flatten_error: None,
        known_orders: KnownOrders::default(),
        reject_tracker: ConsecutiveRejectTracker::default(),
        held_unknown_symbols: Vec::new(),
        accepted_differences,
        accepted_differences_date: today_ist,
        accepted_differences_dirty: false,
        trading_lock,
        trading_lock_dirty: false,
        last_reconciliation: ReconciliationReport::default(),
        last_reconcile_error: None,
        recent_warnings: Vec::new(),
        mailbox,
        reconcile_schedule: ReconcileSchedule::new(reconcile_interval, now.mono),
        position_reads: FollowUp::new(now.mono),
        flatten_steps: FollowUp::new(now.mono),
        cfg,
    })
}
