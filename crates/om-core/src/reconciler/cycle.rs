//! One full reconciliation cycle: at start, on reconnect and at a set interval (`INT-4`).

use super::eod::flag_if_prior_day_unverified;
use super::merge::{KnownOrders, Merge, MergeFindings};
use super::positions::{comparison_window_start, detect_position_mismatches, PositionMismatch};
use super::report::{FillShortfallSummary, ReconciliationReport};
use crate::market_data::MarketHub;
use chrono::{DateTime, Duration, Utc};
use om_broker::{
    BrokerAdapter, BrokerTradeSnapshot, HoldingSnapshot, MarginsSnapshot, PositionsSnapshot,
};
use om_domain::{
    map_broker_status, reconcile_unknown_order, BrokerOrderSnapshot, ClientTag, OmConfig, Order,
    OrderEvent, OrderRole, OrderSource, OrderState, ReconcileMatch, TradingMode, Validity,
};
use om_risk::{
    recover_account, AccountExecutor, CancelOrderCommand, ExecutionCommand, ExecutionStateProvider,
    FlattenSession, HaltController, HaltReason, PositionSnapshotScope, ReplaceReconciliation,
};
use om_storage::Ledger;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;
use uuid::Uuid;

/// Bound recent history only. Active orders are always included.
const RECENT_ORDERS: u32 = 2_000;

/// Everything one account's reconciliation works on.
pub(crate) struct ReconcileContext<'c, 'a> {
    pub(crate) adapter: &'c dyn BrokerAdapter,
    pub(crate) executor: &'c mut AccountExecutor<'a>,
    pub(crate) ledger: &'c mut Ledger,
    pub(crate) flatten_sessions: &'c mut Vec<FlattenSession>,
    pub(crate) known_orders: &'c mut KnownOrders,
    /// Position differences the operator accepted by resuming, by instrument. Entries whose
    /// difference has changed or gone are removed, and entries expire across IST date rollover.
    pub(crate) accepted_differences: &'c mut BTreeMap<String, i64>,
    pub(crate) accepted_differences_date: &'c mut String,
    pub(crate) accepted_differences_dirty: &'c mut bool,
    pub(crate) hub: &'c MarketHub,
    pub(crate) state: &'c dyn ExecutionStateProvider,
    pub(crate) config: &'c OmConfig,
    /// Authoritative wall clock for this cycle (injectable for deterministic multi-day soaks).
    pub(crate) now_utc: DateTime<Utc>,
    /// Monotonic instant for this cycle.
    pub(crate) now_mono: Instant,
    /// Asked between broker reads. A waiting Halt must not queue behind them.
    pub(crate) halt_waiting: &'c dyn Fn() -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconcileError {
    /// Stopped early because a Halt is waiting. Run it again afterwards.
    Interrupted,
    Failed(String),
}

impl std::fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interrupted => f.write_str("reconciliation gave way to a Halt"),
            Self::Failed(detail) => f.write_str(detail),
        }
    }
}

/// What the broker said, read in an order that lets later reads explain earlier ones.
#[derive(Debug)]
pub(crate) struct BrokerReading {
    orders: Vec<BrokerOrderSnapshot>,
    trades: Vec<BrokerTradeSnapshot>,
    pub(crate) positions: PositionsSnapshot,
    pub(crate) unsupported_positions: usize,
    /// Rows of any kind this version of OM cannot represent.
    unsupported_rows: usize,
}

/// Broker state for the actor to keep after a successful reconciliation.
#[derive(Debug)]
pub(crate) struct ReconciledState {
    pub(crate) reading: BrokerReading,
    pub(crate) holdings: Vec<HoldingSnapshot>,
    pub(crate) margins: Option<MarginsSnapshot>,
}

/// Reconciles the ledger with the broker. Runs on the account's own thread.
///
/// Order postbacks are held back while the broker is read and applied afterwards, so an update
/// that arrives in between is neither lost nor overwritten by an older snapshot (`ADR-09`).
pub(crate) fn reconcile(
    ctx: ReconcileContext<'_, '_>,
    is_startup: bool,
) -> Result<(ReconciliationReport, ReconciledState), ReconcileError> {
    let reconciled_utc = ctx.now_utc;
    Cycle {
        ctx,
        report: ReconciliationReport {
            reconciled_utc,
            ..Default::default()
        },
        halt: None,
        cancels: Vec::new(),
    }
    .run(is_startup)
}

struct Cycle<'c, 'a> {
    ctx: ReconcileContext<'c, 'a>,
    report: ReconciliationReport,
    /// First reason found to stop trading. Acted on last, when the ledger is up to date.
    halt: Option<HaltReason>,
    cancels: Vec<Uuid>,
}

impl Cycle<'_, '_> {
    fn run(
        mut self,
        is_startup: bool,
    ) -> Result<(ReconciliationReport, ReconciledState), ReconcileError> {
        let held_postbacks = HeldPostbacks::start(self.ctx.hub);

        self.verify_audit(is_startup);
        let had_orders = self
            .ctx
            .ledger
            .count_orders_for_account(self.ctx.executor.account_id(), self.ctx.executor.mode())
            .map_err(|e| failed("cannot count orders", e))?
            > 0;
        if is_startup || !self.ctx.executor.is_recovered() {
            self.recover()?;
        }

        let mut reading = self.read_broker()?;
        self.give_way_to_halt()?;
        let holdings = self
            .ctx
            .adapter
            .fetch_holdings()
            .map_err(|e| failed("fetch_holdings failed", e))?;
        self.give_way_to_halt()?;
        let margins = self.read_margins();
        self.report.unsupported_broker_rows = reading.unsupported_rows + holdings.unsupported.len();

        if is_startup && !had_orders {
            self.check_cold_boot(&reading);
        }
        self.merge_reading(&reading)?;
        self.merge_postbacks(held_postbacks.release());
        self.check_positions(&mut reading)?;
        self.list_fill_shortfalls();
        self.send_waiting_cancels();
        self.update_flatten_sessions(&reading);
        self.halt_if_needed(&reading, &holdings.items);

        Ok((
            self.report,
            ReconciledState {
                reading,
                holdings: holdings.items,
                margins,
            },
        ))
    }

    fn give_way_to_halt(&self) -> Result<(), ReconcileError> {
        if (self.ctx.halt_waiting)() {
            Err(ReconcileError::Interrupted)
        } else {
            Ok(())
        }
    }

    /// Verifies the whole audit chain at startup and only its newest entry afterwards.
    fn verify_audit(&mut self, is_startup: bool) {
        let result = if is_startup {
            self.ctx.ledger.verify_audit_chain().map(|_| ())
        } else {
            self.ctx.ledger.verify_audit_head_fast()
        };
        if let Err(err) = result {
            self.report
                .warnings
                .push(format!("audit chain verification failed: {err}"));
            self.halt.get_or_insert(HaltReason::AuditIntegrityFailure {
                detail: err.to_string(),
            });
        }
    }

    fn recover(&mut self) -> Result<(), ReconcileError> {
        let recovery = recover_account(
            self.ctx.executor,
            self.ctx.ledger,
            self.ctx.state,
            self.ctx.config,
            self.ctx.now_utc,
            self.ctx.now_mono,
        )
        .map_err(|e| failed("account startup recovery failed", e))?;
        self.report.recovered_requeued = recovery.orders.requeued.len();
        self.report.recovered_closed_unsent = recovery.orders.closed_unsent.len();
        self.report.recovered_needs_reconciliation = recovery.orders.needs_reconciliation.len();
        *self.ctx.flatten_sessions = recovery.flatten_sessions;
        Ok(())
    }

    fn read_broker(&self) -> Result<BrokerReading, ReconcileError> {
        let adapter = self.ctx.adapter;
        let orders = adapter
            .fetch_orders()
            .map_err(|e| failed("fetch_orders failed", e))?;
        self.give_way_to_halt()?;
        let trades = adapter
            .fetch_trades()
            .map_err(|e| failed("fetch_trades failed", e))?;
        self.give_way_to_halt()?;
        let positions = adapter
            .fetch_positions(self.ctx.now_utc)
            .map_err(|e| failed("fetch_positions failed", e))?;
        Ok(BrokerReading {
            unsupported_positions: positions.unsupported.len(),
            unsupported_rows: orders.unsupported.len()
                + trades.unsupported.len()
                + positions.unsupported.len(),
            orders: orders.items,
            trades: trades.items,
            positions: positions.positions,
        })
    }

    /// Margins are not needed to reconcile, and the Risk Gate refuses new risk without them.
    fn read_margins(&mut self) -> Option<MarginsSnapshot> {
        match self.ctx.adapter.fetch_margins(self.ctx.now_utc) {
            Ok(margins) => Some(margins),
            Err(e) => {
                self.report
                    .warnings
                    .push(format!("fetch_margins failed: {e}"));
                None
            }
        }
    }

    /// An empty ledger facing an active account has no memory of who placed what (`ADR-13`).
    /// Positions already explicitly accepted by the operator via `resume` do not re-trigger a cold
    /// boot halt on restart; any unaccepted or changed position still halts.
    fn check_cold_boot(&mut self, reading: &BrokerReading) {
        let has_unaccepted_position = reading.positions.net.iter().any(|p| {
            if p.quantity == 0 {
                return false;
            }
            let key = format!(
                "{:?}:{}:{:?}",
                p.exchange,
                p.tradingsymbol.to_ascii_uppercase(),
                p.product
            );
            let intraday = p.quantity - p.overnight_quantity;
            self.ctx.accepted_differences.get(&key) != Some(&intraday)
        });
        let broker_is_active = !reading.orders.is_empty() || has_unaccepted_position;
        if broker_is_active {
            self.report.cold_boot_halted = true;
            self.halt.get_or_insert(HaltReason::EmptyDbColdBoot);
        }
    }

    /// Runs `work` with a [`Merge`] on this account and collects what it found.
    fn with_merge(&mut self, work: impl FnOnce(&mut Merge<'_>, &mut ReconciliationReport)) {
        let account_id = self.ctx.executor.account_id().to_string();
        let mut merge = Merge::new(
            &account_id,
            self.ctx.executor.mode(),
            self.ctx.ledger,
            self.ctx.known_orders,
            self.ctx.now_utc,
        );
        work(&mut merge, &mut self.report);
        let MergeFindings {
            halt,
            cancels_to_send,
            fills_recorded,
            warnings,
        } = merge.finish();
        self.report.fills_recorded += fills_recorded;
        self.report.warnings.extend(warnings);
        if self.halt.is_none() {
            self.halt = halt;
        }
        for id in cancels_to_send {
            if !self.cancels.contains(&id) {
                self.cancels.push(id);
            }
        }
    }

    /// Brings every order and trade in `reading` into the ledger. Safe to repeat.
    ///
    /// Unresolved orders are matched first. Importing first would record an order OM itself sent
    /// as somebody else's.
    fn merge_reading(&mut self, reading: &BrokerReading) -> Result<(), ReconcileError> {
        let account_id = self.ctx.executor.account_id().to_string();
        let mode = self.ctx.executor.mode();
        let mut orders = self
            .ctx
            .ledger
            .orders_for_reconciliation(&account_id, mode, RECENT_ORDERS)
            .map_err(|e| failed("cannot load reconciliation orders", e))?;
        let by_id: HashMap<&str, &BrokerOrderSnapshot> = reading
            .orders
            .iter()
            .map(|o| (o.broker_order_id.as_str(), o))
            .collect();
        let mut claimed: HashSet<String> = orders
            .iter()
            .filter_map(|o| o.broker_order_id.clone())
            .collect();

        // These describe the present, so a second pass replaces what the first one found.
        self.report.multi_match_tier2.clear();
        self.report.heuristic_candidates_tier3.clear();
        self.report.held_unknown_symbols.clear();

        let escalate_after = Duration::seconds(self.ctx.config.risk.unknown_escalation_secs as i64);
        self.with_merge(|merge, report| {
            for order in &mut orders {
                if matches!(order.state, OrderState::Unknown { .. }) {
                    resolve_unknown(
                        merge,
                        report,
                        order,
                        reading,
                        &by_id,
                        &mut claimed,
                        escalate_after,
                    );
                }
            }
        });
        self.resolve_pending_replaces(&mut orders, &by_id);

        let hub = self.ctx.hub;
        self.with_merge(|merge, report| {
            for order in &mut orders {
                let Some(id) = order.broker_order_id.clone() else {
                    continue;
                };
                match by_id.get(id.as_str()) {
                    Some(snapshot) => {
                        merge.apply_snapshot(order, snapshot, "ReconcileBrokerSnapshot");
                    }
                    None if !order.state.is_terminal() => {
                        let now_utc = merge.now_utc();
                        if !flag_if_prior_day_unverified(merge, report, order, now_utc) {
                            merge.warn(format!(
                                "order {} is open in the ledger but broker order {id} is not in today's list",
                                order.internal_id
                            ));
                        }
                    }
                    None => {}
                }
            }
            for snapshot in &reading.orders {
                if !claimed.contains(&snapshot.broker_order_id) {
                    import_external(merge, report, snapshot, &account_id, mode, hub);
                }
            }
            for trade in &reading.trades {
                merge.record_trade(trade, None);
            }
        });
        Ok(())
    }

    fn resolve_pending_replaces(
        &mut self,
        orders: &mut [Order],
        by_id: &HashMap<&str, &BrokerOrderSnapshot>,
    ) {
        for order in orders {
            if order.in_flight.pending_replace.is_none() || order.state.is_terminal() {
                continue;
            }
            let Some(snapshot) = order
                .broker_order_id
                .as_deref()
                .and_then(|id| by_id.get(id))
            else {
                continue;
            };
            let id = order.internal_id;
            let result = self.ctx.executor.reconcile_replace(
                self.ctx.ledger,
                id,
                snapshot,
                self.ctx.now_utc,
            );
            match result {
                Ok(ReplaceReconciliation::StillPending) => {}
                Ok(ReplaceReconciliation::Applied | ReplaceReconciliation::NotApplied) => {
                    self.report.pending_replaces_resolved += 1;
                    match self.ctx.ledger.find_by_internal_id(id) {
                        Ok(Some(saved)) => {
                            self.ctx.known_orders.record(&saved);
                            *order = saved;
                        }
                        Ok(None) => {}
                        Err(e) => self
                            .report
                            .warnings
                            .push(format!("cannot reload modified order {id}: {e}")),
                    }
                }
                Err(e) => self
                    .report
                    .warnings
                    .push(format!("cannot resolve modify of {id}: {e}")),
            }
        }
    }

    fn merge_postbacks(&mut self, postbacks: Vec<BrokerOrderSnapshot>) {
        self.report.ws_postbacks_drained = postbacks.len();
        self.with_merge(|merge, _| {
            for order in postbacks {
                merge.apply_update(&order.into());
            }
        });
    }

    /// Halts if OM's own record of what was traded disagrees with the broker (`STP-4`).
    ///
    /// Trades and positions are separate reads, so a fill between them looks like a difference.
    /// Everything is therefore read once more before deciding.
    fn check_positions(&mut self, reading: &mut BrokerReading) -> Result<(), ReconcileError> {
        // Expire accepted intraday differences across IST date rollover even without a daemon
        // restart (`X1-3`).
        let today_ist = self
            .ctx
            .now_utc
            .with_timezone(&om_broker::ist_offset())
            .date_naive()
            .to_string();
        if *self.ctx.accepted_differences_date != today_ist {
            if !self.ctx.accepted_differences.is_empty() {
                self.ctx.accepted_differences.clear();
                *self.ctx.accepted_differences_dirty = true;
            }
            *self.ctx.accepted_differences_date = today_ist.clone();
        }

        // Without these there is nothing sound to compare.
        if self.report.cold_boot_halted || reading.unsupported_rows > 0 {
            return Ok(());
        }
        let first = self.position_mismatches(reading)?;
        let (confirmed, latest) = if self.unaccepted(&first).is_empty() {
            (first.clone(), first)
        } else {
            self.give_way_to_halt()?;
            *reading = self.read_broker()?;
            if reading.unsupported_rows > 0 {
                return Ok(());
            }
            self.merge_reading(reading)?;
            let second = self.position_mismatches(reading)?;
            let confirmed = second.iter().filter(|m| first.contains(m)).cloned();
            (confirmed.collect(), second)
        };

        let unaccepted: Vec<PositionMismatch> = self.unaccepted(&confirmed);
        if !unaccepted.is_empty() {
            let detail: Vec<String> = unaccepted.iter().map(ToString::to_string).collect();
            self.halt.get_or_insert(HaltReason::PositionMismatch {
                detail: detail.join("; "),
            });
        }
        let before_len = self.ctx.accepted_differences.len();
        self.ctx.accepted_differences.retain(|name, diff| {
            latest
                .iter()
                .any(|m| m.instrument == *name && m.difference() == *diff)
        });
        if self.ctx.accepted_differences.len() != before_len {
            *self.ctx.accepted_differences_dirty = true;
        }
        if *self.ctx.accepted_differences_dirty {
            match self.ctx.ledger.save_accepted_position_diffs(
                self.ctx.executor.account_id(),
                self.ctx.executor.mode(),
                self.ctx.accepted_differences,
                &today_ist,
                "reconciliation_pruned_resolved_diffs",
                self.ctx.now_utc,
            ) {
                Ok(_) => *self.ctx.accepted_differences_dirty = false,
                Err(e) => {
                    self.report
                        .warnings
                        .push(format!("cannot persist pruned accepted differences: {e}"));
                }
            }
        }
        self.report.position_mismatches = confirmed;
        Ok(())
    }

    fn position_mismatches(
        &self,
        reading: &BrokerReading,
    ) -> Result<Vec<PositionMismatch>, ReconcileError> {
        let since = comparison_window_start(&reading.trades, self.ctx.now_utc);
        let traded = self
            .ctx
            .ledger
            .net_filled_quantities_since(
                self.ctx.executor.account_id(),
                self.ctx.executor.mode(),
                since,
            )
            .map_err(|e| failed("cannot total recorded fills", e))?;
        Ok(detect_position_mismatches(&traded, &reading.positions.net))
    }

    fn unaccepted(&self, mismatches: &[PositionMismatch]) -> Vec<PositionMismatch> {
        mismatches
            .iter()
            .filter(|m| self.ctx.accepted_differences.get(&m.instrument) != Some(&m.difference()))
            .cloned()
            .collect()
    }

    fn list_fill_shortfalls(&mut self) {
        let account_id = self.ctx.executor.account_id();
        let mode = self.ctx.executor.mode();
        match self.ctx.ledger.find_orders_with_fill_shortfall() {
            Ok(found) => {
                self.report.fill_shortfalls = found
                    .into_iter()
                    .filter(|s| s.order.account_id == account_id && s.order.mode == mode)
                    .map(|s| FillShortfallSummary {
                        internal_id: s.order.internal_id,
                        tradingsymbol: s.order.tradingsymbol,
                        filled_quantity: s.order.filled_quantity,
                        recorded_fills_qty: s.recorded_fills_qty,
                        missing_qty: s.missing_qty,
                    })
                    .collect();
            }
            Err(e) => self
                .report
                .warnings
                .push(format!("cannot list fill shortfalls: {e}")),
        }
    }

    /// Sends cancels that were requested before the broker's order ID was known (`ADR-08`).
    fn send_waiting_cancels(&mut self) {
        for id in std::mem::take(&mut self.cancels) {
            let command = ExecutionCommand::Cancel(CancelOrderCommand {
                internal_id: id,
                reason: "cancel requested before the broker order ID was known".into(),
                now_utc: self.ctx.now_utc,
            });
            match self.ctx.executor.submit(
                self.ctx.ledger,
                command,
                self.ctx.state,
                self.ctx.config,
                self.ctx.now_mono,
            ) {
                Ok(_) => self.report.cancel_latches_fired.push(id),
                Err(e) => self
                    .report
                    .warnings
                    .push(format!("cannot send waiting cancel for {id}: {e}")),
            }
        }
    }

    fn update_flatten_sessions(&mut self, reading: &BrokerReading) {
        let scope = position_scope(reading.unsupported_positions);
        for session in self.ctx.flatten_sessions.iter_mut() {
            let result = session
                .refresh_barriers(self.ctx.ledger, self.ctx.now_utc)
                .and_then(|_| {
                    session.reconcile_positions(
                        self.ctx.executor,
                        self.ctx.ledger,
                        &reading.positions.net,
                        scope,
                        self.ctx.now_utc,
                        self.ctx.now_mono,
                    )
                });
            if let Err(e) = result {
                self.report.warnings.push(format!(
                    "cannot update Flatten session {}: {e}",
                    session.flatten_id
                ));
            }
        }
    }

    fn halt_if_needed(&mut self, reading: &BrokerReading, holdings: &[HoldingSnapshot]) {
        let Some(reason) = self.halt.take() else {
            return;
        };
        HaltController::trigger_halt(
            self.ctx.executor,
            self.ctx.ledger,
            reason.clone(),
            &self.ctx.known_orders.to_vec(),
            &reading.positions.net,
            holdings,
            self.ctx.now_utc,
            self.ctx.now_mono,
        );
        self.report.auto_halt_triggered = Some(reason);
    }
}

/// How much a missing row in a position list proves.
pub(crate) fn position_scope(unsupported_positions: usize) -> PositionSnapshotScope {
    if unsupported_positions == 0 {
        PositionSnapshotScope::Complete
    } else {
        PositionSnapshotScope::Partial
    }
}

fn failed(what: &str, error: impl std::fmt::Display) -> ReconcileError {
    ReconcileError::Failed(format!("{what}: {error}"))
}

/// Matches an order with no broker ID against the broker's list (`ADR-10`).
fn resolve_unknown(
    merge: &mut Merge<'_>,
    report: &mut ReconciliationReport,
    order: &mut Order,
    reading: &BrokerReading,
    by_id: &HashMap<&str, &BrokerOrderSnapshot>,
    claimed: &mut HashSet<String>,
    escalate_after: Duration,
) {
    let claimed_ids: Vec<String> = claimed.iter().cloned().collect();
    match reconcile_unknown_order(order, &reading.orders, &claimed_ids) {
        ReconcileMatch::Tier1Exact { broker_order_id } => {
            let Some(snapshot) = by_id.get(broker_order_id.as_str()) else {
                return;
            };
            if merge.apply_snapshot(order, snapshot, "ReconcileTier1Match") {
                report.matched_unknown_tier1.push(order.internal_id);
            }
            claimed.insert(broker_order_id);
        }
        ReconcileMatch::Tier2MultiMatch { broker_order_ids } => {
            report
                .multi_match_tier2
                .push((order.internal_id, broker_order_ids));
            report.hold_symbol(order.exchange, &order.tradingsymbol);
        }
        ReconcileMatch::Tier3HeuristicCandidates {
            candidate_order_ids,
        } => {
            escalate_if_overdue(merge, report, order, escalate_after);
            report
                .heuristic_candidates_tier3
                .push((order.internal_id, candidate_order_ids));
            report.hold_symbol(order.exchange, &order.tradingsymbol);
        }
        ReconcileMatch::Unmatched => {
            escalate_if_overdue(merge, report, order, escalate_after);
            if matches!(order.state, OrderState::Unknown { escalated: true }) {
                report.hold_symbol(order.exchange, &order.tradingsymbol);
            }
        }
    }
}

/// An order that stays `Unknown` this long blocks its instrument and needs an operator.
fn escalate_if_overdue(
    merge: &mut Merge<'_>,
    report: &mut ReconciliationReport,
    order: &mut Order,
    escalate_after: Duration,
) {
    let from = order.state;
    let waited = merge.now_utc() - order.submitted_utc.unwrap_or(order.created_utc);
    if from != (OrderState::Unknown { escalated: false })
        || waited < escalate_after
        || order
            .apply(OrderEvent::EscalateUnknownTimeout, merge.now_utc())
            .is_err()
    {
        return;
    }
    let detail = serde_json::json!({ "elapsed_secs": waited.num_seconds() }).to_string();
    merge.save(order, from, "EscalateUnknownTimeout", &detail);
    report.escalated_unknowns.push(order.internal_id);
}

/// Records an order that was placed outside OM (`INT-6`).
fn import_external(
    merge: &mut Merge<'_>,
    report: &mut ReconciliationReport,
    snapshot: &BrokerOrderSnapshot,
    account_id: &str,
    mode: TradingMode,
    hub: &MarketHub,
) {
    let id = &snapshot.broker_order_id;
    // Check the whole ledger for terminal orders older than the replay window.
    match merge.find_order(snapshot) {
        Ok(None) => {}
        Ok(Some(_)) => return,
        Err(e) => {
            merge.warn(format!(
                "cannot check whether broker order {id} is known: {e}"
            ));
            return;
        }
    }
    let mut order = external_order(snapshot, account_id, mode, hub, merge.now_utc());
    let detail = serde_json::json!({
        "source": "EXTERNAL",
        "broker_order_id": id,
        "status": format!("{:?}", snapshot.status),
    })
    .to_string();
    if merge.insert(&mut order, "ExternalOrderImport", &detail) {
        report.external_orders_imported.push(id.clone());
    }
}

fn external_order(
    snapshot: &BrokerOrderSnapshot,
    account_id: &str,
    mode: TradingMode,
    hub: &MarketHub,
    now_utc: DateTime<Utc>,
) -> Order {
    let mapped = map_broker_status(
        &snapshot.status,
        snapshot.quantity,
        snapshot.filled_quantity,
    );
    Order {
        internal_id: Uuid::now_v7(),
        parent_internal_id: None,
        request_id: None,
        client_tag: snapshot
            .tag
            .as_deref()
            .and_then(|t| ClientTag::parse(t).ok())
            .unwrap_or_else(|| ClientTag::generate(OrderRole::Entry)),
        broker_order_id: Some(snapshot.broker_order_id.clone()),
        account_id: account_id.to_string(),
        mode,
        source: OrderSource::External,
        role: OrderRole::Entry,
        exchange: snapshot.exchange,
        tradingsymbol: snapshot.tradingsymbol.clone(),
        // Zero means "not in today's instrument master"; only used for display.
        instrument_token: hub
            .find_instrument(snapshot.exchange, &snapshot.tradingsymbol)
            .map_or(0, |i| i.instrument_token),
        side: snapshot.side,
        product: snapshot.product,
        order_type: snapshot.order_type,
        validity: Validity::Day,
        quantity: snapshot.quantity,
        filled_quantity: snapshot.filled_quantity,
        price: snapshot.price,
        trigger_price: snapshot.trigger_price,
        market_protection: None,
        state: mapped.state,
        in_flight: mapped.in_flight,
        cancel_requested: false,
        mod_count: 0,
        broker_sub_status: Some(format!("{:?}", snapshot.status)),
        reject_reason_plain: snapshot.status_message.clone(),
        reject_reason_raw: snapshot.status_message.clone(),
        version: 1,
        submitted_utc: Some(snapshot.order_timestamp_utc),
        created_utc: snapshot.order_timestamp_utc,
        updated_utc: now_utc,
    }
}

/// Holds order postbacks back while the broker is read. If the cycle ends early, they go to the
/// live inbox instead of being stranded.
struct HeldPostbacks<'h> {
    hub: &'h MarketHub,
    released: bool,
}

impl<'h> HeldPostbacks<'h> {
    fn start(hub: &'h MarketHub) -> Self {
        if !hub.is_postback_buffering() {
            hub.start_postback_buffering();
        }
        Self {
            hub,
            released: false,
        }
    }

    fn release(mut self) -> Vec<BrokerOrderSnapshot> {
        self.released = true;
        self.hub.finish_postback_buffering()
    }
}

impl Drop for HeldPostbacks<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.hub.abort_postback_buffering();
        }
    }
}
