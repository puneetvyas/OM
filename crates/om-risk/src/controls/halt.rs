//! Halt: stop new risk immediately, keep what protects open positions (`STP-1`, `STP-4..6`).
//!
//! The orders to stop come from the ledger, not from the caller, so a stale or incomplete list cannot
//! leave one live. Broker cancels are sent before anything is saved, so a slow or failing ledger cannot delay
//! them. All changed orders are then saved in one transaction, falling back to one save per order
//! if the batch fails.

use super::StopControlError;
use crate::execution::{AccountExecutor, CancelSave};
use crate::gate::HoldingPositionSummary;
use chrono::{DateTime, Utc};
use om_broker::{HoldingSnapshot, PositionEntry};
use om_domain::{
    is_protective_stop, Exchange, Money, Order, OrderEvent, OrderRole, OrderState, Product, Side,
    TradingMode, TransitionError, TransitionOutcome,
};
use om_storage::{Ledger, WriteOutcome};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Instant;
use uuid::Uuid;

/// Typed cause of an account Halt persisted in SQLite `accounts.halt_reason` and `audit_log` (`STP-1`, `STP-4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HaltReason {
    ManualOperator {
        note: Option<String>,
    },
    DailyLossLimitBreached {
        daily_loss: Money,
        limit: Money,
    },
    PositionMismatch {
        detail: String,
    },
    ConsecutiveBrokerRejections {
        count: u32,
        threshold: u32,
    },
    TerminalOrderAnomaly {
        internal_id: Uuid,
        detail: String,
    },
    OverFillAnomaly {
        internal_id: Uuid,
        cumulative_filled: u64,
        order_qty: u64,
    },
    EmptyDbColdBoot,
    AuditIntegrityFailure {
        detail: String,
    },
}

impl HaltReason {
    pub fn summary(&self) -> String {
        match self {
            Self::ManualOperator { note: Some(n) } => format!("MANUAL_HALT: {n}"),
            Self::ManualOperator { note: None } => "MANUAL_HALT".into(),
            Self::DailyLossLimitBreached { daily_loss, limit } => {
                format!("AUTO_HALT_RSK4_DAILY_LOSS: loss={daily_loss} >= limit={limit}")
            }
            Self::PositionMismatch { detail } => {
                format!("AUTO_HALT_POSITION_MISMATCH: {detail}")
            }
            Self::ConsecutiveBrokerRejections { count, threshold } => {
                format!("AUTO_HALT_CONSECUTIVE_REJECTS: {count}/{threshold}")
            }
            Self::TerminalOrderAnomaly {
                internal_id,
                detail,
            } => format!("AUTO_HALT_TERMINAL_ANOMALY ({internal_id}): {detail}"),
            Self::OverFillAnomaly {
                internal_id,
                cumulative_filled,
                order_qty,
            } => format!(
                "AUTO_HALT_OVERFILL ({internal_id}): cumulative_filled={cumulative_filled} > max_qty={order_qty}"
            ),
            Self::EmptyDbColdBoot => "AUTO_HALT_EMPTY_DB_COLD_BOOT (ADR-13)".into(),
            Self::AuditIntegrityFailure { detail } => {
                format!("AUTO_HALT_AUDIT_INTEGRITY: {detail}")
            }
        }
    }
}

/// Counts consecutive broker rejections per account to trigger `STP-4` auto-Halt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsecutiveRejectTracker {
    consecutive_rejects: u32,
}

impl ConsecutiveRejectTracker {
    pub fn count(&self) -> u32 {
        self.consecutive_rejects
    }

    pub fn record_accepted(&mut self) {
        self.consecutive_rejects = 0;
    }

    /// Takes the limit on every call, because the operator can tighten it while OM runs.
    pub fn record_rejection(&mut self, threshold: u32) -> Option<HaltReason> {
        self.consecutive_rejects = self.consecutive_rejects.saturating_add(1);
        if self.consecutive_rejects >= threshold.max(1) {
            Some(HaltReason::ConsecutiveBrokerRejections {
                count: self.consecutive_rejects,
                threshold,
            })
        } else {
            None
        }
    }
}

/// Classifies an order state-machine transition result into an optional `STP-4` auto-Halt trigger.
pub fn classify_fsm_auto_halt(
    internal_id: Uuid,
    result: &Result<TransitionOutcome, TransitionError>,
) -> Option<HaltReason> {
    match result {
        Ok(TransitionOutcome::AnomalyRequireHalt { reason }) => {
            Some(HaltReason::TerminalOrderAnomaly {
                internal_id,
                detail: reason.clone(),
            })
        }
        Err(TransitionError::InvalidFillQuantity {
            cumulative,
            order_qty,
        }) => Some(HaltReason::OverFillAnomaly {
            internal_id,
            cumulative_filled: *cumulative,
            order_qty: *order_qty,
        }),
        _ => None,
    }
}

/// Per-order result reported by `Halt` / `Flatten` (`STP-6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopOrderAction {
    PreservedProtectiveStop,
    PreservedFlattenClose,
    PurgedQueuedEntry,
    DiscardedDraft,
    BlockedInRiskCheck,
    CancelLatchedInFlight,
    CancelRequested {
        broker_order_id: String,
    },
    CancelResent {
        broker_order_id: String,
    },
    CancelFailed {
        broker_order_id: Option<String>,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopOrderOutcome {
    pub internal_id: Uuid,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub state_after: OrderState,
    pub action: StopOrderAction,
}

/// Full verifiable report of what `Halt` achieved (`STP-6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltReport {
    pub account_id: String,
    pub mode: TradingMode,
    pub reason: HaltReason,
    pub halt_persisted: bool,
    pub strategy_pause_requested: bool,
    pub purged_queued_order_ids: Vec<Uuid>,
    pub preserved_protective_stop_ids: Vec<Uuid>,
    pub preserved_flatten_close_ids: Vec<Uuid>,
    pub order_outcomes: Vec<StopOrderOutcome>,
    pub ledger_errors: Vec<String>,
    pub anchor_warnings: Vec<String>,
    pub halted_utc: DateTime<Utc>,
}

impl HaltReport {
    pub fn failed_cancels(&self) -> Vec<&StopOrderOutcome> {
        self.order_outcomes
            .iter()
            .filter(|o| matches!(o.action, StopOrderAction::CancelFailed { .. }))
            .collect()
    }

    pub fn all_cancels_succeeded(&self) -> bool {
        self.failed_cancels().is_empty()
    }
}

/// Controller orchestrating fast batched Halt and confirmed Resume (`STP-1`, `STP-4`, `STP-5`, `STP-6`).
pub struct HaltController;

impl HaltController {
    /// Immediately halts `executor`'s account and mode with no confirmation prompt (`CLI-3`, `STP-1`).
    ///
    /// 1. Tries to save `is_halted = true`. A failure is reported and never stops the cancels.
    /// 2. Loads every open order from the ledger and removes queued entries.
    /// 3. Sends all broker cancels, keeping Flatten closes and protective stops that fit the
    ///    position they protect.
    /// 4. Saves every changed order in one transaction, or one by one if that fails.
    ///
    /// `last_known` is a safety net: orders the caller still holds in memory. It is used only where
    /// the ledger cannot answer (it is unreadable, fails its audit check, or never saved a broker
    /// order ID that the caller received). Pass an empty slice if there are none.
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_halt(
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        reason: HaltReason,
        last_known: &[Order],
        positions: &[PositionEntry],
        holdings: &[HoldingSnapshot],
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> HaltReport {
        Self::halt_orders(
            executor, ledger, reason, last_known, positions, holdings, now_utc, now_mono,
        )
        .0
    }

    /// As [`Self::trigger_halt`], and also returns the orders it considered, as they are now.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn halt_orders(
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        reason: HaltReason,
        last_known: &[Order],
        positions: &[PositionEntry],
        holdings: &[HoldingSnapshot],
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> (HaltReport, Vec<Order>) {
        let mut ledger_errors = Vec::new();
        let mut anchor_warnings = Vec::new();
        let reason_text = reason.summary();
        let account_id = executor.account_id().to_string();
        let mode = executor.mode();

        // 1. Persist Halt first (best-effort so audit/disk failure never blocks broker cancels).
        let halt_persisted =
            match ledger.set_account_halted(&account_id, true, Some(&reason_text), now_utc) {
                Ok(WriteOutcome::Committed) => true,
                Ok(WriteOutcome::CommittedAnchorPending { anchor_error }) => {
                    anchor_warnings.push(anchor_error);
                    true
                }
                Err(err) => {
                    ledger_errors.push(format!(
                        "set_account_halted failed (continuing cancels): {err}"
                    ));
                    false
                }
            };

        // 2. Queued entries lose their place in the queue first, then are closed with the rest.
        let purged = executor.purge_entries_on_halt();
        let purged_queued_order_ids: Vec<Uuid> = purged.iter().map(|o| o.internal_id).collect();
        let mut orders = orders_to_stop(executor, ledger, last_known, purged, &mut ledger_errors);
        let mut order_outcomes = Vec::with_capacity(orders.len());

        // 3. Dispatch ALL broker cancels FIRST, recording mutated indices for ONE batched SQLite save!
        let mut remaining_coverage = build_inventory_coverage_map(positions, holdings);
        let mut preserved_protective_stop_ids = Vec::new();
        let mut preserved_flatten_close_ids = Vec::new();
        // (index into `orders`, from_state, event_label, detail_json)
        let mut mutated_order_specs: Vec<(usize, OrderState, String, String)> = Vec::new();

        for (idx, order) in orders.iter_mut().enumerate() {
            let from_before = order.state;
            if from_before == OrderState::RiskCheck
                && purged_queued_order_ids.contains(&order.internal_id)
            {
                let reason = format!("Purged from rate queue by Halt: {reason_text}");
                if let Err(err) = order.apply(OrderEvent::RiskBlocked { reason }, now_utc) {
                    ledger_errors.push(format!("purge FSM error for {}: {err}", order.internal_id));
                    continue;
                }
                mutated_order_specs.push((
                    idx,
                    from_before,
                    "HaltPurgeQueuedEntry".into(),
                    serde_json::json!({"halt_reason": reason_text}).to_string(),
                ));
                order_outcomes.push(StopOrderOutcome {
                    internal_id: order.internal_id,
                    exchange: order.exchange,
                    tradingsymbol: order.tradingsymbol.clone(),
                    state_after: order.state,
                    action: StopOrderAction::PurgedQueuedEntry,
                });
                continue;
            }

            let key = InventoryKey {
                exchange: order.exchange,
                tradingsymbol: order.tradingsymbol.trim().to_ascii_uppercase(),
                product: order.product,
            };
            let rem_signed = remaining_coverage.get(&key).copied().unwrap_or(0);
            let order_rem = order.max_remaining_quantity();
            let fits_coverage = order_rem > 0
                && match order.side {
                    Side::Sell => rem_signed > 0 && order_rem <= rem_signed as u64,
                    Side::Buy => rem_signed < 0 && order_rem <= rem_signed.unsigned_abs(),
                };

            // Preserve active risk-reducing Flatten close orders during a subsequent Halt!
            if order.role == OrderRole::Flatten && fits_coverage {
                consume_coverage(&mut remaining_coverage, key, order.side, order_rem);
                preserved_flatten_close_ids.push(order.internal_id);
                order_outcomes.push(StopOrderOutcome {
                    internal_id: order.internal_id,
                    exchange: order.exchange,
                    tradingsymbol: order.tradingsymbol.clone(),
                    state_after: order.state,
                    action: StopOrderAction::PreservedFlattenClose,
                });
                continue;
            }

            // STP-1: Preserve protective stops ONLY up to aggregate inventory!
            if fits_coverage
                && is_protective_stop(
                    Some(&order.client_tag),
                    order.order_type,
                    order.side,
                    rem_signed,
                )
            {
                consume_coverage(&mut remaining_coverage, key, order.side, order_rem);
                preserved_protective_stop_ids.push(order.internal_id);
                order_outcomes.push(StopOrderOutcome {
                    internal_id: order.internal_id,
                    exchange: order.exchange,
                    tradingsymbol: order.tradingsymbol.clone(),
                    state_after: order.state,
                    action: StopOrderAction::PreservedProtectiveStop,
                });
                continue;
            }

            let (outcome, maybe_label) = cancel_or_block_in_memory_and_broker(
                executor,
                ledger,
                order,
                "HaltSweep",
                &reason_text,
                now_utc,
                now_mono,
                &mut ledger_errors,
                &mut anchor_warnings,
            );
            if let Some((label, detail)) = maybe_label {
                mutated_order_specs.push((idx, from_before, label, detail));
            }
            order_outcomes.push(outcome);
        }

        // 4. Persist all mutated orders in ONE atomic SQLite batch (fallback per-order on stale version)!
        persist_halt_batch_with_fallback(
            ledger,
            &mut orders,
            &mutated_order_specs,
            now_utc,
            &mut ledger_errors,
            &mut anchor_warnings,
        );

        let report = HaltReport {
            account_id,
            mode,
            reason,
            halt_persisted,
            strategy_pause_requested: true,
            purged_queued_order_ids,
            preserved_protective_stop_ids,
            preserved_flatten_close_ids,
            order_outcomes,
            ledger_errors,
            anchor_warnings,
            halted_utc: now_utc,
        };
        (report, orders)
    }

    /// Explicitly clears `is_halted` after operator review (`CLI-3`, `STP-5`).
    pub fn resume_from_halt(
        ledger: &mut Ledger,
        account_id: &str,
        confirmed: bool,
        operator_note: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StopControlError> {
        if !confirmed {
            return Err(StopControlError::ConfirmationRequired {
                action: "resume_from_halt",
            });
        }
        if operator_note.trim().is_empty() {
            return Err(StopControlError::MissingOperatorNote);
        }
        if ledger.is_integrity_failed() {
            return Err(StopControlError::LedgerIntegrityFailed);
        }
        Ok(ledger.set_account_halted(account_id, false, Some(operator_note.trim()), now_utc)?)
    }

    /// Resumes from Halt AND saves IST-date-scoped accepted position differences in ONE atomic
    /// SQLite transaction (`STP-5`, `ADR-25`).
    #[allow(clippy::too_many_arguments)]
    pub fn resume_from_halt_with_accepted_diffs(
        ledger: &mut Ledger,
        account_id: &str,
        mode: om_domain::TradingMode,
        diffs: &std::collections::BTreeMap<String, i64>,
        ist_date: &str,
        confirmed: bool,
        operator_note: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StopControlError> {
        if !confirmed {
            return Err(StopControlError::ConfirmationRequired {
                action: "resume_from_halt",
            });
        }
        if operator_note.trim().is_empty() {
            return Err(StopControlError::MissingOperatorNote);
        }
        if ledger.is_integrity_failed() {
            return Err(StopControlError::LedgerIntegrityFailed);
        }
        Ok(ledger.resume_account_with_accepted_diffs(
            account_id,
            mode,
            diffs,
            ist_date,
            operator_note.trim(),
            now_utc,
        )?)
    }
}

/// Every order Halt must consider. The ledger decides, except where it cannot know better than an
/// in-memory copy; see [`HaltController::trigger_halt`].
fn orders_to_stop(
    executor: &AccountExecutor<'_>,
    ledger: &Ledger,
    last_known: &[Order],
    purged: Vec<Order>,
    ledger_errors: &mut Vec<String>,
) -> Vec<Order> {
    let (mut orders, ledger_is_complete) =
        match ledger.load_open_orders(executor.account_id(), executor.mode()) {
            Ok(orders) => (orders, !ledger.is_integrity_failed()),
            Err(err) => {
                ledger_errors.push(format!(
                    "open orders unreadable (using last known copies): {err}"
                ));
                (Vec::new(), false)
            }
        };
    for known in last_known.iter().filter(|o| {
        o.account_id == executor.account_id() && o.mode == executor.mode() && !o.state.is_terminal()
    }) {
        match orders
            .iter_mut()
            .find(|o| o.internal_id == known.internal_id)
        {
            // The broker accepted it but saving the acknowledgement failed.
            Some(saved) if saved.broker_order_id.is_none() && known.broker_order_id.is_some() => {
                let version = saved.version;
                *saved = known.clone();
                saved.version = version;
            }
            Some(_) => {}
            None if ledger_is_complete => {}
            None => orders.push(known.clone()),
        }
    }
    for order in purged {
        if !orders.iter().any(|o| o.internal_id == order.internal_id) {
            orders.push(order);
        }
    }
    orders
}

/// Converts broker `HoldingSnapshot` slice to Risk Gate `HoldingPositionSummary`s.
pub fn holdings_to_risk_summaries(holdings: &[HoldingSnapshot]) -> Vec<HoldingPositionSummary> {
    holdings
        .iter()
        .map(|h| HoldingPositionSummary {
            exchange: h.exchange,
            tradingsymbol: h.tradingsymbol.clone(),
            underlying: h.tradingsymbol.clone(),
            quantity: h.quantity.saturating_add(h.t1_quantity),
        })
        .collect()
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct InventoryKey {
    exchange: Exchange,
    tradingsymbol: String,
    product: Product,
}

fn build_inventory_coverage_map(
    positions: &[PositionEntry],
    holdings: &[HoldingSnapshot],
) -> HashMap<InventoryKey, i64> {
    let mut map: HashMap<InventoryKey, i64> = HashMap::new();
    for p in positions {
        let key = InventoryKey {
            exchange: p.exchange,
            tradingsymbol: p.tradingsymbol.trim().to_ascii_uppercase(),
            product: p.product,
        };
        *map.entry(key).or_insert(0) += p.quantity;
    }
    for h in holdings {
        let sellable = h.quantity.saturating_add(h.t1_quantity) as i64;
        if sellable > 0 {
            let key = InventoryKey {
                exchange: h.exchange,
                tradingsymbol: h.tradingsymbol.trim().to_ascii_uppercase(),
                product: Product::CNC,
            };
            *map.entry(key).or_insert(0) += sellable;
        }
    }
    map
}

fn consume_coverage(map: &mut HashMap<InventoryKey, i64>, key: InventoryKey, side: Side, qty: u64) {
    if let Some(entry) = map.get_mut(&key) {
        match side {
            Side::Sell => *entry = (*entry - qty as i64).max(0),
            Side::Buy => *entry = (*entry + qty as i64).min(0),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn cancel_or_block_in_memory_and_broker(
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    order: &mut Order,
    event_prefix: &str,
    reason_text: &str,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
    ledger_errors: &mut Vec<String>,
    anchor_warnings: &mut Vec<String>,
) -> (StopOrderOutcome, Option<(String, String)>) {
    let mut persist_spec = None;
    let action = match order.state {
        OrderState::Draft => {
            if let Err(err) = order.apply(OrderEvent::DiscardDraft, now_utc) {
                ledger_errors.push(format!(
                    "DiscardDraft FSM error for {}: {err}",
                    order.internal_id
                ));
            } else {
                persist_spec = Some((
                    format!("{event_prefix}DiscardDraft"),
                    serde_json::json!({"reason": reason_text}).to_string(),
                ));
            }
            StopOrderAction::DiscardedDraft
        }
        OrderState::RiskCheck => {
            executor.forget_queued(order.internal_id);
            if let Err(err) = order.apply(
                OrderEvent::RiskBlocked {
                    reason: reason_text.to_string(),
                },
                now_utc,
            ) {
                ledger_errors.push(format!(
                    "RiskBlocked FSM error for {}: {err}",
                    order.internal_id
                ));
            } else {
                persist_spec = Some((
                    format!("{event_prefix}BlockRiskCheck"),
                    serde_json::json!({"reason": reason_text}).to_string(),
                ));
            }
            StopOrderAction::BlockedInRiskCheck
        }
        OrderState::Submitting | OrderState::Unknown { .. } => {
            if !order.cancel_requested {
                if let Err(err) = order.apply(OrderEvent::RequestCancel, now_utc) {
                    ledger_errors.push(format!(
                        "RequestCancel latch FSM error for {}: {err}",
                        order.internal_id
                    ));
                } else {
                    persist_spec = Some((
                        format!("{event_prefix}LatchCancel"),
                        serde_json::json!({"reason": reason_text}).to_string(),
                    ));
                }
            }
            StopOrderAction::CancelLatchedInFlight
        }
        OrderState::Acknowledged | OrderState::PartiallyFilled => {
            let broker_id = order.broker_order_id.clone();
            match executor.cancel_order_emergency(
                ledger,
                order,
                event_prefix,
                reason_text,
                now_utc,
                now_mono,
                CancelSave::Deferred,
            ) {
                Ok(res) => {
                    ledger_errors.extend(res.ledger_errors);
                    anchor_warnings.extend(res.anchor_warnings);
                    if res.broker_accepted {
                        let bid = broker_id.unwrap_or_default();
                        persist_spec = Some((
                            format!("{event_prefix}RequestCancel"),
                            serde_json::json!({"broker_order_id": bid, "reason": reason_text})
                                .to_string(),
                        ));
                        if res.resent {
                            StopOrderAction::CancelResent {
                                broker_order_id: bid,
                            }
                        } else {
                            StopOrderAction::CancelRequested {
                                broker_order_id: bid,
                            }
                        }
                    } else {
                        let err_msg = res
                            .broker_error
                            .unwrap_or_else(|| "unknown broker cancel error".into());
                        persist_spec = Some((
                            format!("{event_prefix}CancelFailed"),
                            serde_json::json!({"error": err_msg}).to_string(),
                        ));
                        StopOrderAction::CancelFailed {
                            broker_order_id: broker_id,
                            error: err_msg,
                        }
                    }
                }
                Err(err) => StopOrderAction::CancelFailed {
                    broker_order_id: broker_id,
                    error: err.to_string(),
                },
            }
        }
        OrderState::Filled
        | OrderState::PartiallyCancelled
        | OrderState::Blocked
        | OrderState::NotFilled => StopOrderAction::DiscardedDraft,
    };

    (
        StopOrderOutcome {
            internal_id: order.internal_id,
            exchange: order.exchange,
            tradingsymbol: order.tradingsymbol.clone(),
            state_after: order.state,
            action,
        },
        persist_spec,
    )
}

pub(super) fn persist_halt_batch_with_fallback(
    ledger: &mut Ledger,
    orders: &mut [Order],
    mutated_specs: &[(usize, OrderState, String, String)],
    now_utc: DateTime<Utc>,
    ledger_errors: &mut Vec<String>,
    anchor_warnings: &mut Vec<String>,
) {
    if mutated_specs.is_empty() {
        return;
    }

    // Attempt fast 1-tx batch save first (50 orders in ~10 ms instead of ~370 ms!).
    let batch_ok = {
        let mut refs: Vec<(&mut Order, Option<OrderState>, String, String)> =
            Vec::with_capacity(mutated_specs.len());

        // Borrow disjoint elements of `orders` safely via index map or fallback if duplicate index.
        let mut order_map: HashMap<usize, &mut Order> = orders.iter_mut().enumerate().collect();
        for (idx, from, label, detail) in mutated_specs {
            if let Some(ord) = order_map.remove(idx) {
                refs.push((ord, Some(*from), label.clone(), detail.clone()));
            }
        }

        match ledger.save_order_transitions_batch(&mut refs, now_utc) {
            Ok(WriteOutcome::Committed) => true,
            Ok(WriteOutcome::CommittedAnchorPending { anchor_error }) => {
                anchor_warnings.push(anchor_error);
                true
            }
            Err(_) => false,
        }
    };

    if batch_ok {
        return;
    }

    // Fallback: isolate individual stale-version / ledger errors so every valid order still saves!
    for (idx, from, label, detail) in mutated_specs {
        match ledger.save_order_transition(&mut orders[*idx], Some(*from), label, detail, now_utc) {
            Ok(WriteOutcome::Committed) => {}
            Ok(WriteOutcome::CommittedAnchorPending { anchor_error }) => {
                anchor_warnings.push(anchor_error);
            }
            Err(err) => {
                ledger_errors.push(format!(
                    "ledger transition '{label}' failed for {}: {err}",
                    orders[*idx].internal_id
                ));
            }
        }
    }
}
