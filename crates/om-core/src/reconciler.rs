//! WS-Buffer-First Startup & Periodic Broker Reconciliation (`ADR-09`, `ADR-10`, `ADR-13`).
//!
//! Safety & hardening invariants:
//! - RAII `PostbackBufferGuard` ensures a failed reconciliation NEVER leaves `WsPostbackBuffer`
//!   stuck open stranding live fills (`P1`).
//! - Never inflates `filled_quantity` on broker-reduced `Complete` orders (`P0-4`): always uses
//!   exact `snap.filled_quantity`.
//! - Compares ledger fill-derived net positions against broker intraday net positions and
//!   triggers `HaltReason::PositionMismatch` (`STP-4`, `P1`).
//! - Uses full O(N) `verify_audit_chain()` on startup (and `tt doctor`), and O(1)
//!   `verify_audit_head_fast()` on steady-state periodic cycles (`P2`).

use crate::market_hub::MarketHub;
use chrono::{DateTime, Duration, Utc};
use om_broker::{
    BrokerAdapter, BrokerTradeSnapshot, HoldingSnapshot, MarginsSnapshot, PositionEntry,
    PositionsSnapshot,
};
use om_domain::{
    map_kite_status, reconcile_unknown_order, BrokerOrderSnapshot, ClientTag, Exchange,
    KiteBrokerStatus, Money, OmConfig, Order, OrderEvent, OrderRole, OrderSource, OrderState,
    Product, ReconcileMatch, TransitionError, TransitionOutcome, Validity,
};
use om_risk::{
    classify_fsm_auto_halt, recover_account, AccountExecutor, ExecutionCommand,
    ExecutionStateProvider, FlattenSession, HaltController, HaltReason, PositionSnapshotScope,
    ReplaceReconciliation,
};
use om_storage::{FillCompleteness, FillRecord, FillWriteOutcome, Ledger, StorageError};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use uuid::Uuid;

/// Seconds in `Unknown` before escalating to `Unknown (Escalated · Symbol Held)` (`ACT-1`, `ADR-10`).
pub const UNKNOWN_ESCALATION_SECS: i64 = 30;

/// Fresh broker snapshots pulled during one reconciliation cycle.
#[derive(Debug, Clone)]
pub struct ReconciledSnapshots {
    pub positions: PositionsSnapshot,
    pub holdings: Vec<HoldingSnapshot>,
    pub margins: Option<MarginsSnapshot>,
    pub broker_orders: Vec<BrokerOrderSnapshot>,
    pub broker_trades: Vec<BrokerTradeSnapshot>,
    pub unsupported_rows: usize,
}

/// Serializable summary of an order whose `filled_quantity` exceeds persisted `fills` rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillShortfallSummary {
    pub internal_id: Uuid,
    pub tradingsymbol: String,
    pub filled_quantity: u64,
    pub recorded_fills_qty: u64,
    pub missing_qty: u64,
}

/// Complete, auditable outcome of one reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReconciliationReport {
    pub reconciled_utc: DateTime<Utc>,
    pub recovered_requeued: usize,
    pub recovered_closed_unsent: usize,
    pub recovered_needs_reconciliation: usize,
    pub cold_boot_halted: bool,
    pub matched_unknown_tier1: Vec<Uuid>,
    pub multi_match_tier2: Vec<(Uuid, Vec<String>)>,
    pub heuristic_candidates_tier3: Vec<(Uuid, Vec<String>)>,
    pub escalated_unknowns: Vec<Uuid>,
    pub held_unknown_symbols: Vec<(Exchange, String)>,
    pub pending_replaces_resolved: usize,
    pub cancel_latches_fired: Vec<Uuid>,
    pub external_orders_imported: Vec<String>,
    pub fills_recorded: usize,
    pub fill_shortfalls: Vec<FillShortfallSummary>,
    pub position_mismatches: Vec<String>,
    pub ws_postbacks_drained: usize,
    pub unsupported_broker_rows: usize,
    pub auto_halt_triggered: Option<HaltReason>,
    pub warnings: Vec<String>,
}

/// RAII guard that requeues buffered WS postbacks into the live inbox if reconciliation returns
/// early with an error (`P1`: prevents stranding live updates when one reconcile fails).
struct PostbackBufferGuard<'a> {
    hub: &'a MarketHub,
    disarmed: bool,
}

impl<'a> PostbackBufferGuard<'a> {
    fn arm(hub: &'a MarketHub) -> Self {
        if !hub.is_postback_buffering() {
            hub.start_postback_buffering();
        }
        Self {
            hub,
            disarmed: false,
        }
    }

    fn finish_and_drain(mut self) -> Vec<BrokerOrderSnapshot> {
        self.disarmed = true;
        self.hub.finish_postback_buffering()
    }
}

impl Drop for PostbackBufferGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.hub.abort_postback_buffering_requeue();
        }
    }
}

/// Applies one broker snapshot monotonically to a local order and returns the FSM transition result.
///
/// **P0-4 safety rule:** NEVER inflates `filled_quantity` to `order.quantity` on `Complete`.
/// If the broker completed an order at a smaller quantity than originally tracked (e.g. modified
/// externally in Kite from 20 down to 5 and filled), records exact `snap.filled_quantity` (`5`)
/// via `ClosedPartialCancelled` so fills and positions are never overstated.
pub fn apply_broker_snapshot_to_order(
    order: &mut Order,
    snap: &BrokerOrderSnapshot,
    now_utc: DateTime<Utc>,
) -> Result<TransitionOutcome, TransitionError> {
    let bid = snap.broker_order_id.clone();
    let reason = snap
        .status_message
        .clone()
        .unwrap_or_else(|| format!("broker status {:?}", snap.status));

    let event = match snap.status {
        KiteBrokerStatus::Complete => {
            if snap.filled_quantity == 0 {
                return Ok(TransitionOutcome::AnomalyRequireHalt {
                    reason: format!(
                        "broker reported Complete for {bid} with filled_quantity=0 (local qty={})",
                        order.quantity
                    ),
                });
            }
            if snap.filled_quantity < order.quantity {
                // Broker reduced order quantity externally (or closed below original qty):
                // preserve EXACT filled_quantity and close terminally without inflating fills!
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id: bid,
                    cumulative_filled: snap.filled_quantity,
                    reason: format!(
                        "broker completed at reduced quantity {}/{} ({reason})",
                        snap.filled_quantity, order.quantity
                    ),
                }
            } else {
                OrderEvent::TradeFill {
                    broker_order_id: bid,
                    cumulative_filled: snap.filled_quantity,
                }
            }
        }
        KiteBrokerStatus::Cancelled | KiteBrokerStatus::Rejected => {
            if snap.filled_quantity == 0 {
                OrderEvent::ClosedZeroFill {
                    broker_order_id: Some(bid),
                    plain_reason: reason.clone(),
                    raw_reason: snap.status_message.clone(),
                }
            } else if snap.filled_quantity < order.quantity {
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id: bid,
                    cumulative_filled: snap.filled_quantity,
                    reason,
                }
            } else {
                OrderEvent::TradeFill {
                    broker_order_id: bid,
                    cumulative_filled: snap.filled_quantity,
                }
            }
        }
        _ => {
            if snap.filled_quantity > order.filled_quantity {
                OrderEvent::TradeFill {
                    broker_order_id: bid,
                    cumulative_filled: snap.filled_quantity,
                }
            } else {
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: bid,
                    sub_status: Some(format!("{:?}", snap.status)),
                }
            }
        }
    };

    order.apply(event, now_utc)
}

/// Runs one complete WS-Buffer-First reconciliation cycle for an account (`ADR-09`, `ADR-13`).
///
/// Must be called on the account's dedicated blocking actor thread (never on a Tokio worker).
#[allow(clippy::too_many_arguments)]
pub fn run_reconciliation_cycle(
    is_startup: bool,
    adapter: &dyn BrokerAdapter,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    flatten_sessions: &mut Vec<FlattenSession>,
    last_known_orders: &mut HashMap<Uuid, Order>,
    hub: &MarketHub,
    state_provider: &dyn ExecutionStateProvider,
    config: &OmConfig,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> Result<(ReconciliationReport, ReconciledSnapshots), String> {
    let account_id = executor.account_id().to_string();
    let mode = executor.mode();
    let mut report = ReconciliationReport {
        reconciled_utc: now_utc,
        ..Default::default()
    };

    // Arm RAII guard BEFORE calling any REST snapshot endpoints (ADR-09, P1):
    // if ANY step below returns Err, Drop automatically requeues buffered postbacks.
    let buffer_guard = PostbackBufferGuard::arm(hub);

    // 1. Audit check: full O(N) chain on startup; O(1) head check on steady-state cycles (P2).
    let mut pending_auto_halt: Option<HaltReason> = None;
    let audit_res = if is_startup {
        ledger.verify_audit_chain().map(|_| ())
    } else {
        ledger.verify_audit_head_fast()
    };
    if let Err(err) = audit_res {
        pending_auto_halt = Some(HaltReason::AuditIntegrityFailure {
            detail: err.to_string(),
        });
        report
            .warnings
            .push(format!("audit chain verification failed: {err}"));
    }

    // Count existing local orders BEFORE importing anything so we can detect Empty-DB Cold Boot.
    let prior_local_order_count = ledger
        .count_orders_for_account(&account_id, mode)
        .unwrap_or(0);

    // 2. Run startup order + Flatten recovery when booting or if executor isn't ready yet (E12).
    if is_startup || !executor.is_recovered() {
        match recover_account(executor, ledger, state_provider, config, now_utc, now_mono) {
            Ok(rec) => {
                report.recovered_requeued = rec.orders.requeued.len();
                report.recovered_closed_unsent = rec.orders.closed_unsent.len();
                report.recovered_needs_reconciliation = rec.orders.needs_reconciliation.len();
                *flatten_sessions = rec.flatten_sessions;
            }
            Err(err) => {
                return Err(format!("account startup recovery failed: {err}"));
            }
        }
    }

    // 3. Pull authoritative broker snapshots while WS postbacks buffer safely in memory.
    let orders_batch = adapter
        .fetch_orders()
        .map_err(|e| format!("fetch_orders failed: {e}"))?;
    let trades_batch = adapter
        .fetch_trades()
        .map_err(|e| format!("fetch_trades failed: {e}"))?;
    let positions_res = adapter
        .fetch_positions(now_utc)
        .map_err(|e| format!("fetch_positions failed: {e}"))?;
    let holdings_batch = adapter
        .fetch_holdings()
        .map_err(|e| format!("fetch_holdings failed: {e}"))?;
    let margins = match adapter.fetch_margins(now_utc) {
        Ok(m) => Some(m),
        Err(e) => {
            report
                .warnings
                .push(format!("fetch_margins unavailable during reconcile: {e}"));
            None
        }
    };

    let unsupported_rows = orders_batch.unsupported.len()
        + trades_batch.unsupported.len()
        + positions_res.unsupported.len()
        + holdings_batch.unsupported.len();
    report.unsupported_broker_rows = unsupported_rows;

    let broker_orders = orders_batch.items;
    let broker_trades = trades_batch.items;
    let positions = positions_res.positions;
    let holdings = holdings_batch.items;

    // Detect ADR-13 Empty-DB Cold Boot (local DB had zero orders while broker has active exposure/orders).
    let broker_has_activity =
        !broker_orders.is_empty() || positions.net.iter().any(|p| p.quantity != 0);
    if is_startup && prior_local_order_count == 0 && broker_has_activity {
        report.cold_boot_halted = true;
        if pending_auto_halt.is_none() {
            pending_auto_halt = Some(HaltReason::EmptyDbColdBoot);
        }
    }

    let broker_by_id: HashMap<String, BrokerOrderSnapshot> = broker_orders
        .iter()
        .map(|b| (b.broker_order_id.clone(), b.clone()))
        .collect();

    let mut local_orders = ledger
        .list_orders_for_account(&account_id, mode, 2_000)
        .map_err(|e| format!("list_orders_for_account failed: {e}"))?;

    let mut claimed_broker_ids: HashSet<String> = local_orders
        .iter()
        .filter_map(|o| o.broker_order_id.clone())
        .collect();

    // 4A. Reconcile Unknown / UnknownEscalated orders FIRST via 3-Tier Tag Ladder (ADR-10).
    let mut latched_cancel_ids: Vec<Uuid> = Vec::new();
    for local in &mut local_orders {
        if !matches!(local.state, OrderState::Unknown { .. }) {
            continue;
        }
        let claimed_vec: Vec<String> = claimed_broker_ids.iter().cloned().collect();
        match reconcile_unknown_order(local, &broker_orders, &claimed_vec) {
            ReconcileMatch::Tier1Exact { broker_order_id } => {
                claimed_broker_ids.insert(broker_order_id.clone());
                if let Some(snap) = broker_by_id.get(&broker_order_id) {
                    let from_state = local.state;
                    let res = apply_broker_snapshot_to_order(local, snap, now_utc);
                    if let Some(halt_reason) = classify_fsm_auto_halt(local.internal_id, &res) {
                        if pending_auto_halt.is_none() {
                            pending_auto_halt = Some(halt_reason);
                        }
                    } else if let Ok(outcome) = res {
                        if !matches!(outcome, TransitionOutcome::IgnoredStale) {
                            let detail = serde_json::json!({
                                "tier": 1,
                                "broker_order_id": broker_order_id,
                                "status": format!("{:?}", snap.status),
                            })
                            .to_string();
                            if let Err(e) = ledger.save_order_transition(
                                local,
                                Some(from_state),
                                "ReconcileTier1Match",
                                &detail,
                                now_utc,
                            ) {
                                report.warnings.push(format!(
                                    "failed to save Tier-1 match for {}: {e}",
                                    local.internal_id
                                ));
                            }
                            last_known_orders.insert(local.internal_id, local.clone());
                        }
                        report.matched_unknown_tier1.push(local.internal_id);
                        if matches!(outcome, TransitionOutcome::TransitionedFireLatchedCancel)
                            || (local.cancel_requested
                                && !local.state.is_terminal()
                                && !local.in_flight.pending_cancel)
                        {
                            latched_cancel_ids.push(local.internal_id);
                        }
                    }
                }
            }
            ReconcileMatch::Tier2MultiMatch { broker_order_ids } => {
                report
                    .multi_match_tier2
                    .push((local.internal_id, broker_order_ids));
                report
                    .held_unknown_symbols
                    .push((local.exchange, local.tradingsymbol.clone()));
            }
            ReconcileMatch::Tier3HeuristicCandidates {
                candidate_order_ids,
            } => {
                escalate_if_overdue(local, ledger, last_known_orders, now_utc, &mut report);
                report
                    .heuristic_candidates_tier3
                    .push((local.internal_id, candidate_order_ids));
                report
                    .held_unknown_symbols
                    .push((local.exchange, local.tradingsymbol.clone()));
            }
            ReconcileMatch::Unmatched => {
                escalate_if_overdue(local, ledger, last_known_orders, now_utc, &mut report);
                if matches!(local.state, OrderState::Unknown { escalated: true }) {
                    report
                        .held_unknown_symbols
                        .push((local.exchange, local.tradingsymbol.clone()));
                }
            }
        }
    }

    // 4B. Reconcile known local orders (pending replaces + monotonic status/fill updates).
    for local in &mut local_orders {
        let Some(bid) = local.broker_order_id.clone() else {
            continue;
        };
        let Some(snap) = broker_by_id.get(&bid) else {
            continue;
        };

        if local.in_flight.pending_replace.is_some() && !local.state.is_terminal() {
            match executor.reconcile_replace(ledger, local.internal_id, snap, now_utc) {
                Ok(ReplaceReconciliation::Applied) | Ok(ReplaceReconciliation::NotApplied) => {
                    if let Ok(Some(reloaded)) = ledger.find_by_internal_id(local.internal_id) {
                        *local = reloaded;
                        last_known_orders.insert(local.internal_id, local.clone());
                    }
                    report.pending_replaces_resolved += 1;
                }
                Ok(ReplaceReconciliation::StillPending) => {}
                Err(e) => {
                    report.warnings.push(format!(
                        "reconcile_replace error for {}: {e}",
                        local.internal_id
                    ));
                }
            }
        }

        let from_state = local.state;
        let res = apply_broker_snapshot_to_order(local, snap, now_utc);
        if let Some(halt_reason) = classify_fsm_auto_halt(local.internal_id, &res) {
            if pending_auto_halt.is_none() {
                pending_auto_halt = Some(halt_reason);
            }
        } else if let Ok(outcome) = res {
            if !matches!(outcome, TransitionOutcome::IgnoredStale) {
                let detail = serde_json::json!({
                    "broker_order_id": bid,
                    "status": format!("{:?}", snap.status),
                    "filled_quantity": snap.filled_quantity,
                })
                .to_string();
                if let Err(e) = ledger.save_order_transition(
                    local,
                    Some(from_state),
                    "ReconcileBrokerSnapshot",
                    &detail,
                    now_utc,
                ) {
                    report.warnings.push(format!(
                        "failed to save reconcile update for {}: {e}",
                        local.internal_id
                    ));
                }
                last_known_orders.insert(local.internal_id, local.clone());
            }
            if (matches!(outcome, TransitionOutcome::TransitionedFireLatchedCancel)
                || (local.cancel_requested
                    && !local.state.is_terminal()
                    && !local.in_flight.pending_cancel))
                && !latched_cancel_ids.contains(&local.internal_id)
            {
                latched_cancel_ids.push(local.internal_id);
            }
        }
    }

    // 4C. Import unclaimed broker orders AFTER tag matching as OrderSource::External (INT-6, ADR-13).
    for snap in &broker_orders {
        if claimed_broker_ids.contains(&snap.broker_order_id) {
            continue;
        }
        if let Some(ref tag) = snap.tag {
            if ledger.find_by_client_tag(tag).ok().flatten().is_some() {
                continue;
            }
        }
        if ledger
            .find_by_broker_order_id(&account_id, mode, &snap.broker_order_id)
            .ok()
            .flatten()
            .is_some()
        {
            continue;
        }

        let mapped = map_kite_status(&snap.status, snap.quantity, snap.filled_quantity);
        let token = hub
            .find_instrument(snap.exchange, &snap.tradingsymbol)
            .map(|i| i.instrument_token)
            .unwrap_or(0);
        let client_tag = snap
            .tag
            .as_deref()
            .and_then(|t| ClientTag::parse(t).ok())
            .unwrap_or_else(|| ClientTag::generate(OrderRole::Entry));
        let mut ext = Order {
            internal_id: Uuid::now_v7(),
            parent_internal_id: None,
            request_id: None,
            client_tag,
            broker_order_id: Some(snap.broker_order_id.clone()),
            account_id: account_id.clone(),
            mode,
            source: OrderSource::External,
            role: OrderRole::Entry,
            exchange: snap.exchange,
            tradingsymbol: snap.tradingsymbol.clone(),
            instrument_token: token,
            side: snap.side,
            product: snap.product,
            order_type: snap.order_type,
            validity: Validity::Day,
            quantity: snap.quantity,
            filled_quantity: snap.filled_quantity,
            price: snap.price,
            trigger_price: snap.trigger_price,
            market_protection: None,
            state: mapped.state,
            in_flight: mapped.in_flight,
            cancel_requested: false,
            mod_count: 0,
            broker_sub_status: Some(format!("{:?}", snap.status)),
            reject_reason_plain: snap.status_message.clone(),
            reject_reason_raw: snap.status_message.clone(),
            version: 1,
            submitted_utc: Some(snap.order_timestamp_utc),
            created_utc: snap.order_timestamp_utc,
            updated_utc: now_utc,
        };
        let detail = serde_json::json!({
            "source": "EXTERNAL",
            "broker_order_id": snap.broker_order_id,
            "status": format!("{:?}", snap.status),
        })
        .to_string();
        if let Err(e) =
            ledger.save_order_transition(&mut ext, None, "ExternalOrderImport", &detail, now_utc)
        {
            report.warnings.push(format!(
                "failed to import external order {}: {e}",
                snap.broker_order_id
            ));
        } else {
            claimed_broker_ids.insert(snap.broker_order_id.clone());
            report
                .external_orders_imported
                .push(snap.broker_order_id.clone());
            last_known_orders.insert(ext.internal_id, ext.clone());
            local_orders.push(ext);
        }
    }

    // 4D. Record broker trades into `fills` (deduplicated; auto-Halt on conflicting duplicates!).
    for trade in &broker_trades {
        let Ok(Some(mut order)) =
            ledger.find_by_broker_order_id(&account_id, mode, &trade.broker_order_id)
        else {
            continue;
        };
        let fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: trade.broker_order_id.clone(),
            broker_trade_id: trade.broker_trade_id.clone(),
            qty: trade.quantity,
            price: trade.average_price,
            est_charges: Money::ZERO,
            actual_charges: None,
            filled_utc: trade.fill_timestamp_utc,
        };
        let from_state = order.state;
        let detail = serde_json::json!({
            "broker_trade_id": trade.broker_trade_id,
            "qty": trade.quantity,
            "price": trade.average_price.to_string(),
        })
        .to_string();
        match ledger.record_fill_and_order_transition(
            &mut order,
            from_state,
            "ReconcileTradeFill",
            &detail,
            &fill,
            now_utc,
        ) {
            Ok(FillWriteOutcome::Applied { fills, .. }) => {
                report.fills_recorded += 1;
                if let FillCompleteness::Incomplete { missing } = fills {
                    report.warnings.push(format!(
                        "order {} has temporary fill shortfall of {missing} qty",
                        order.internal_id
                    ));
                }
                last_known_orders.insert(order.internal_id, order);
            }
            Ok(FillWriteOutcome::DuplicateIgnored) => {}
            Err(StorageError::ConflictingDuplicateFill {
                broker_order_id,
                broker_trade_id,
                detail,
            }) => {
                if pending_auto_halt.is_none() {
                    pending_auto_halt = Some(HaltReason::PositionMismatch {
                        detail: format!(
                            "conflicting duplicate fill {broker_order_id}/{broker_trade_id}: {detail}"
                        ),
                    });
                }
            }
            Err(e) => {
                report.warnings.push(format!(
                    "failed to record trade {} for order {}: {e}",
                    trade.broker_trade_id, trade.broker_order_id
                ));
            }
        }
    }

    if let Ok(shortfalls) = ledger.find_orders_with_fill_shortfall() {
        report.fill_shortfalls = shortfalls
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

    // 4E. Drain buffered WS postbacks monotonically (disarming RAII abort guard).
    let buffered_postbacks = buffer_guard.finish_and_drain();
    report.ws_postbacks_drained = buffered_postbacks.len();
    for pb in &buffered_postbacks {
        apply_postback_to_ledger(
            &account_id,
            mode,
            pb,
            ledger,
            last_known_orders,
            &mut pending_auto_halt,
            &mut latched_cancel_ids,
            &mut report.warnings,
            now_utc,
        );
    }

    // 4F. Compare ledger net filled positions against broker intraday net positions (`STP-4`, `P1`).
    // Skip when unsupported broker rows exist or on cold-boot (already halting with EmptyDbColdBoot).
    if !report.cold_boot_halted && unsupported_rows == 0 {
        match ledger.net_filled_quantities(&account_id, mode) {
            Ok(ledger_net) => {
                let mismatches = detect_position_mismatches(&ledger_net, &positions.net);
                if !mismatches.is_empty() {
                    let detail = mismatches.join("; ");
                    report.position_mismatches = mismatches;
                    if pending_auto_halt.is_none() {
                        pending_auto_halt = Some(HaltReason::PositionMismatch { detail });
                    }
                }
            }
            Err(e) => {
                report.warnings.push(format!(
                    "failed to compute ledger net positions for STP-4 check: {e}"
                ));
            }
        }
    }

    // 4G. Fire any persisted `cancel_requested = true` latches through AccountExecutor (ADR-08).
    for id in latched_cancel_ids {
        let cmd = ExecutionCommand::Cancel(om_risk::CancelOrderCommand {
            internal_id: id,
            reason: "Latched cancel fired after broker_order_id resolved (ADR-08)".into(),
            now_utc,
        });
        match executor.submit(ledger, cmd, state_provider, config, now_mono) {
            Ok(_) => report.cancel_latches_fired.push(id),
            Err(e) => report
                .warnings
                .push(format!("failed to fire latched cancel for {id}: {e}")),
        }
    }

    // 4H. Refresh Flatten barriers and reconcile positions AFTER saving fills & closures (E10).
    for session in flatten_sessions.iter_mut() {
        if let Err(e) = session.refresh_barriers(ledger, now_utc) {
            report
                .warnings
                .push(format!("flatten refresh_barriers failed: {e}"));
        }
        if let Err(e) = session.reconcile_positions(
            executor,
            ledger,
            &positions.net,
            PositionSnapshotScope::Complete,
            now_utc,
            now_mono,
        ) {
            report
                .warnings
                .push(format!("flatten reconcile_positions failed: {e}"));
        }
    }

    // 5. Trigger STP-4 auto-Halt if any anomaly, mismatch, or cold-boot boundary was detected.
    if let Some(reason) = pending_auto_halt {
        let last_known_vec: Vec<Order> = last_known_orders.values().cloned().collect();
        let _halt_report = HaltController::trigger_halt(
            executor,
            ledger,
            reason.clone(),
            &last_known_vec,
            &positions.net,
            &holdings,
            now_utc,
            now_mono,
        );
        report.auto_halt_triggered = Some(reason);
    }

    report.held_unknown_symbols.sort_by(|a, b| {
        format!("{:?}", a.0)
            .cmp(&format!("{:?}", b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    report.held_unknown_symbols.dedup();

    Ok((
        report,
        ReconciledSnapshots {
            positions,
            holdings,
            margins,
            broker_orders,
            broker_trades,
            unsupported_rows,
        },
    ))
}

/// Compares ledger fill-derived net quantities against broker intraday net positions
/// (`broker.quantity - broker.overnight_quantity`) per `(Exchange, Symbol, Product)` (`STP-4`).
pub fn detect_position_mismatches(
    ledger_net: &HashMap<(Exchange, String, Product), i64>,
    broker_positions: &[PositionEntry],
) -> Vec<String> {
    let mut broker_intraday: HashMap<(Exchange, String, Product), i64> = HashMap::new();
    for p in broker_positions {
        let intraday = p.quantity - p.overnight_quantity;
        *broker_intraday
            .entry((p.exchange, p.tradingsymbol.to_ascii_uppercase(), p.product))
            .or_insert(0) += intraday;
    }

    let mut all_keys: Vec<(Exchange, String, Product)> = ledger_net
        .keys()
        .chain(broker_intraday.keys())
        .cloned()
        .collect();
    all_keys.sort_by(|a, b| {
        format!("{:?}", a.0)
            .cmp(&format!("{:?}", b.0))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| format!("{:?}", a.2).cmp(&format!("{:?}", b.2)))
    });
    all_keys.dedup();

    let mut mismatches = Vec::new();
    for key in all_keys {
        let l_qty = ledger_net.get(&key).copied().unwrap_or(0);
        let b_qty = broker_intraday.get(&key).copied().unwrap_or(0);
        if l_qty != b_qty {
            mismatches.push(format!(
                "{:?}:{}:{:?} ledger_intraday_qty={} != broker_intraday_qty={}",
                key.0, key.1, key.2, l_qty, b_qty
            ));
        }
    }
    mismatches
}

/// Applies one live WS postback monotonically to the ledger (used both during reconcile drain and
/// during steady-state actor ticks).
#[allow(clippy::too_many_arguments)]
pub fn apply_postback_to_ledger(
    account_id: &str,
    mode: om_domain::TradingMode,
    pb: &BrokerOrderSnapshot,
    ledger: &mut Ledger,
    last_known_orders: &mut HashMap<Uuid, Order>,
    pending_auto_halt: &mut Option<HaltReason>,
    latched_cancel_ids: &mut Vec<Uuid>,
    warnings: &mut Vec<String>,
    now_utc: DateTime<Utc>,
) {
    let local_opt = ledger
        .find_by_broker_order_id(account_id, mode, &pb.broker_order_id)
        .ok()
        .flatten()
        .or_else(|| {
            pb.tag
                .as_deref()
                .and_then(|t| ledger.find_by_client_tag(t).ok().flatten())
                .filter(|o| o.account_id == account_id && o.mode == mode)
        });
    let Some(mut local) = local_opt else {
        return;
    };
    let from_state = local.state;
    let res = apply_broker_snapshot_to_order(&mut local, pb, now_utc);
    if let Some(halt_reason) = classify_fsm_auto_halt(local.internal_id, &res) {
        if pending_auto_halt.is_none() {
            *pending_auto_halt = Some(halt_reason);
        }
        return;
    }
    if let Ok(outcome) = res {
        if !matches!(outcome, TransitionOutcome::IgnoredStale) {
            let detail = serde_json::json!({
                "source": "WS_POSTBACK",
                "broker_order_id": pb.broker_order_id,
                "status": format!("{:?}", pb.status),
                "filled_quantity": pb.filled_quantity,
            })
            .to_string();
            if let Err(e) = ledger.save_order_transition(
                &mut local,
                Some(from_state),
                "WsPostback",
                &detail,
                now_utc,
            ) {
                warnings.push(format!(
                    "failed to save WS postback for {}: {e}",
                    local.internal_id
                ));
            }
            last_known_orders.insert(local.internal_id, local.clone());
        }
        if matches!(outcome, TransitionOutcome::TransitionedFireLatchedCancel)
            && !latched_cancel_ids.contains(&local.internal_id)
        {
            latched_cancel_ids.push(local.internal_id);
        }
    }
}

fn escalate_if_overdue(
    local: &mut Order,
    ledger: &mut Ledger,
    last_known_orders: &mut HashMap<Uuid, Order>,
    now_utc: DateTime<Utc>,
    report: &mut ReconciliationReport,
) {
    if !matches!(local.state, OrderState::Unknown { escalated: false }) {
        return;
    }
    let anchor = local.submitted_utc.unwrap_or(local.created_utc);
    if now_utc - anchor < Duration::seconds(UNKNOWN_ESCALATION_SECS) {
        return;
    }
    let from = local.state;
    if local
        .apply(OrderEvent::EscalateUnknownTimeout, now_utc)
        .is_ok()
    {
        let detail = serde_json::json!({
            "elapsed_secs": (now_utc - anchor).num_seconds(),
            "reason": "unknown_30s_escalation",
        })
        .to_string();
        if let Err(e) = ledger.save_order_transition(
            local,
            Some(from),
            "EscalateUnknownTimeout",
            &detail,
            now_utc,
        ) {
            report.warnings.push(format!(
                "failed to save Unknown escalation for {}: {e}",
                local.internal_id
            ));
        }
        last_known_orders.insert(local.internal_id, local.clone());
        report.escalated_unknowns.push(local.internal_id);
    }
}

/// Computes realized + unrealized P&L sum from a position snapshot for Risk Gate `RSK-4`.
pub fn aggregate_positions_pnl(positions: &[PositionEntry]) -> (Money, Money) {
    let mut realised = Money::ZERO;
    let mut unrealised = Money::ZERO;
    for p in positions {
        realised = realised + p.realised_pnl;
        unrealised = unrealised + p.unrealised_pnl;
    }
    (realised, unrealised)
}
