//! Flatten: close positions completely, never twice (`STP-2`, `ACT-7`, `ADR-21`).
//!
//! One leg exists per exchange, symbol and product. The ledger row of a leg's close order is the
//! authority on what happened to it; the leg phase is brought into line with that row before any
//! decision, in normal running and after a restart alike.
//!
//! A leg is `PositionVerifiedFlat` only when all of these hold:
//! - the broker reports a zero position;
//! - its close order is withdrawn or terminal, so nothing can still execute;
//! - no other order that could execute is open on the same instrument and product.
//!
//! A session is `Completed` only when every leg is `PositionVerifiedFlat`.

use super::halt::{
    cancel_or_block_in_memory_and_broker, persist_halt_batch_with_fallback, HaltController,
    HaltReason, HaltReport, StopOrderOutcome,
};
use super::StopControlError;
use crate::execution::{
    AccountExecutor, CancelSave, ExecutionCommand, ExecutionError, ExecutionEvent,
    ExecutionStateProvider, SubmissionReceipt,
};
use crate::gate::{RiskAction, RiskEvaluationRequest, RiskGate, RiskOverrides, RuleId, RuleStatus};
use chrono::{DateTime, Duration, Utc};
use om_broker::{HoldingSnapshot, PositionEntry};
use om_domain::{
    Exchange, MarketProtection, Money, OmConfig, Order, OrderRole, OrderSource, OrderState,
    OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_storage::{Ledger, StorageError};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;
use uuid::Uuid;

/// Scope of positions targeted by `Flatten` (`STP-2`, `POS-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlattenTarget {
    AllPositions,
    SelectedSymbols(Vec<(Exchange, String)>),
}

impl FlattenTarget {
    pub fn matches(&self, exchange: Exchange, tradingsymbol: &str) -> bool {
        match self {
            Self::AllPositions => true,
            Self::SelectedSymbols(list) => list
                .iter()
                .any(|(ex, sym)| *ex == exchange && sym.eq_ignore_ascii_case(tradingsymbol.trim())),
        }
    }

    /// Whether Flatten with this target would close `position`.
    pub fn would_close(&self, position: &PositionEntry) -> bool {
        is_closable(position) && self.matches(position.exchange, &position.tradingsymbol)
    }
}

/// Whether a position list can prove that something is absent from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionSnapshotScope {
    /// The broker's full position list.
    Complete,
    /// Possibly incomplete: a missing row means nothing.
    Partial,
}

/// How Flatten prices its close orders (#6: supports bounded limit exits when feed is stale!).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlattenPricing {
    /// Standard Market close with mandatory non-zero `market_protection` (requires fresh feed).
    Market { market_protection: MarketProtection },
    /// Operator-confirmed bounded `Limit` close prices per `"EXCHANGE:SYMBOL:PRODUCT"` or
    /// `"EXCHANGE:SYMBOL"` so positions can still be closed safely when the feed is stale (#6)!
    BoundedLimit {
        prices: BTreeMap<String, Price>,
        operator_note: String,
    },
}

impl Default for FlattenPricing {
    fn default() -> Self {
        Self::Market {
            market_protection: MarketProtection::Auto,
        }
    }
}

/// Longest wait between two close orders for a leg that makes no progress.
const MAX_LEG_RETRY_SECS: i64 = 30;

/// What happened to the latest closes of one leg, so that a leg that cannot be closed is retried
/// without flooding the broker or the ledger. Kept in memory only: a restart may retry at once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct LegRetry {
    /// Position the leg had. A change means progress, which clears the rest.
    net_quantity: i64,
    /// Rules that refused the latest close. The same refusal is not recorded twice.
    refused_by: Vec<RuleId>,
    attempts: u32,
    not_before: Option<DateTime<Utc>>,
}

impl LegRetry {
    /// Counts one close order. The first may be replaced at once, later ones after 1, 2, 4...
    /// seconds.
    fn record_attempt(&mut self, now_utc: DateTime<Utc>) {
        self.attempts += 1;
        self.not_before = (self.attempts > 1).then(|| {
            let secs = 1_i64
                .checked_shl(self.attempts - 2)
                .unwrap_or(MAX_LEG_RETRY_SECS);
            now_utc + Duration::seconds(secs.clamp(1, MAX_LEG_RETRY_SECS))
        });
    }
}

/// Top-level Flatten lifecycle status persisted in SQLite `flatten_sessions.status` (`P0-D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlattenStatus {
    Active,
    /// Irreversible terminal status: EVERY targeted leg is affirmatively `PositionVerifiedFlat`!
    Completed,
}

impl FlattenStatus {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Completed => "Completed",
        }
    }
}

/// Per-`(Exchange, Symbol, Product)` leg lifecycle (`P0-C`, `P0-D`, #1–#4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlattenLegPhase {
    /// Waiting for every tracked conflicting order ID to show **affirmative terminal evidence** (`P0-C`).
    WaitingForCancels { tracked_order_ids: Vec<Uuid> },
    /// All conflicting orders affirmatively confirmed terminal; ready to create close intent.
    Ready,
    /// Close intent persisted durably in SQLite BEFORE enqueueing/sending (#1, `P0-D`).
    IntentPersisted {
        intent_internal_id: Uuid,
        side: Side,
        quantity: u64,
    },
    /// Approved & queued in `AccountExecutor`'s priority queue (still `Active`, NEVER `Completed`, #2!).
    Queued {
        intent_internal_id: Uuid,
        side: Side,
        quantity: u64,
    },
    /// Broker accepted or returned ambiguous `Unknown` (still `Active` until position verified 0!).
    Submitted {
        intent_internal_id: Uuid,
        broker_order_id: Option<String>,
        side: Side,
        quantity: u64,
        ambiguous_unknown: bool,
        post_broker_ledger_error: Option<String>,
    },
    /// Affirmatively verified via reconciled broker position snapshot (`net_qty == 0`, irreversible!).
    PositionVerifiedFlat,
}

impl FlattenLegPhase {
    /// The close order's ID, side and quantity, while the leg has one.
    fn intent(&self) -> Option<(Uuid, Side, u64)> {
        match self {
            Self::IntentPersisted {
                intent_internal_id,
                side,
                quantity,
            }
            | Self::Queued {
                intent_internal_id,
                side,
                quantity,
            }
            | Self::Submitted {
                intent_internal_id,
                side,
                quantity,
                ..
            } => Some((*intent_internal_id, *side, *quantity)),
            Self::WaitingForCancels { .. } | Self::Ready | Self::PositionVerifiedFlat => None,
        }
    }

    pub fn intent_internal_id(&self) -> Option<Uuid> {
        self.intent().map(|(id, _, _)| id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlattenLegState {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub product: Product,
    pub phase: FlattenLegPhase,
}

/// Summary of submitting ready Flatten legs into `AccountExecutor::submit` (separated from dispatch!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlattenSubmitSummary {
    pub flatten_id: Uuid,
    pub queued_legs: Vec<(String, Uuid)>,
    pub blocked_or_warn_legs: Vec<(String, String)>,
    pub still_waiting_legs: Vec<String>,
}

/// Result of correlating [`ExecutionEvent`]s into [`FlattenSession`] without losing in-memory
/// progress if SQLite persistence hits a transient/integrity error after broker acceptance (#1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlattenApplyResult {
    pub updated_legs: Vec<String>,
    pub persist_error: Option<String>,
}

/// Durable, per-`(Exchange, Symbol, Product)` leg-level Flatten coordinator (`STP-2`, `ADR-21`, `P0-C`, `P0-D`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlattenSession {
    pub flatten_id: Uuid,
    pub account_id: String,
    pub mode: TradingMode,
    pub target: FlattenTarget,
    pub status: FlattenStatus,
    /// Keyed by `"EXCHANGE:SYMBOL:PRODUCT"` so MIS & CNC on the same symbol are tracked independently (#4).
    pub legs: BTreeMap<String, FlattenLegState>,
    pub halt_report: HaltReport,
    pub conflicting_exit_cancel_outcomes: Vec<StopOrderOutcome>,
    /// How the operator chose to price the closes. Saved, so a restart does not turn a confirmed
    /// limit price into a market order.
    #[serde(default)]
    pub pricing: FlattenPricing,
    #[serde(skip)]
    retries: BTreeMap<String, LegRetry>,
    pub created_utc: DateTime<Utc>,
    pub updated_utc: DateTime<Utc>,
}

impl FlattenSession {
    /// Initiates a durable Flatten session:
    /// 1. Requires `confirmed = true` (`STP-2`).
    /// 2. Runs `HaltController::trigger_halt` ONCE.
    /// 3. Cancels ONLY the preserved protective stops on target symbols (NEVER double-cancelling
    ///    entries already cancelled by Halt, #11!).
    ///    `last_known` has the meaning described on [`HaltController::trigger_halt`].
    /// 4. Creates one durable leg per `(Exchange, Symbol, Product)` and persists to SQLite
    ///    (surfacing persistence errors, `P0-D`).
    #[allow(clippy::too_many_arguments)]
    pub fn initiate(
        confirmed: bool,
        target: FlattenTarget,
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        last_known: &[Order],
        positions: &[PositionEntry],
        holdings: &[HoldingSnapshot],
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<Self, StopControlError> {
        if !confirmed {
            return Err(StopControlError::ConfirmationRequired { action: "flatten" });
        }

        // Step 1: Execute Halt ONCE.
        let (halt_report, mut orders) = HaltController::halt_orders(
            executor,
            ledger,
            HaltReason::ManualOperator {
                note: Some("Initiated by Flatten (STP-2)".into()),
            },
            last_known,
            positions,
            holdings,
            now_utc,
            now_mono,
        );

        // Step 2 (#11): Cancel ONLY orders preserved by Halt (protective stops) on target symbols!
        let preserved_set: HashSet<Uuid> = halt_report
            .preserved_protective_stop_ids
            .iter()
            .copied()
            .collect();
        let account_id = executor.account_id().to_string();
        let mode = executor.mode();
        let mut conflicting_exit_cancel_outcomes = Vec::new();
        let mut ledger_errors = Vec::new();
        let mut anchor_warnings = Vec::new();
        let mut mutated_specs: Vec<(usize, OrderState, String, String)> = Vec::new();

        for (idx, order) in orders.iter_mut().enumerate() {
            if !preserved_set.contains(&order.internal_id)
                || order.state.is_terminal()
                || !target.matches(order.exchange, &order.tradingsymbol)
            {
                continue;
            }
            let from_before = order.state;
            let (outcome, maybe_label) = cancel_or_block_in_memory_and_broker(
                executor,
                ledger,
                order,
                "FlattenCancelProtectedStop",
                "Cancelled by Flatten prior to close (STP-2, ADR-11)",
                now_utc,
                now_mono,
                &mut ledger_errors,
                &mut anchor_warnings,
            );
            if let Some((label, detail)) = maybe_label {
                mutated_specs.push((idx, from_before, label, detail));
            }
            conflicting_exit_cancel_outcomes.push(outcome);
        }
        persist_halt_batch_with_fallback(
            ledger,
            &mut orders,
            &mutated_specs,
            now_utc,
            &mut ledger_errors,
            &mut anchor_warnings,
        );

        // Step 3 (#4): Build per-(Exchange, Symbol, Product) legs from non-zero open positions!
        let mut legs: BTreeMap<String, FlattenLegState> = BTreeMap::new();
        for pos in positions.iter().filter(|p| target.would_close(p)) {
            let key = leg_key(pos.exchange, &pos.tradingsymbol, pos.product);
            let pending_ids: Vec<Uuid> = orders
                .iter()
                .filter(|o| conflicts_with(o, pos.exchange, &pos.tradingsymbol, pos.product))
                .map(|o| o.internal_id)
                .collect();
            let phase = if pending_ids.is_empty() {
                FlattenLegPhase::Ready
            } else {
                FlattenLegPhase::WaitingForCancels {
                    tracked_order_ids: pending_ids,
                }
            };
            legs.entry(key).or_insert(FlattenLegState {
                exchange: pos.exchange,
                tradingsymbol: pos.tradingsymbol.clone(),
                instrument_token: pos.instrument_token,
                product: pos.product,
                phase,
            });
        }

        let status = if legs.is_empty() {
            FlattenStatus::Completed
        } else {
            FlattenStatus::Active
        };

        let mut session = Self {
            flatten_id: Uuid::now_v7(),
            account_id,
            mode,
            target,
            status,
            legs,
            halt_report,
            conflicting_exit_cancel_outcomes,
            pricing: FlattenPricing::default(),
            retries: BTreeMap::new(),
            created_utc: now_utc,
            updated_utc: now_utc,
        };
        session.persist(ledger, now_utc)?;
        Ok(session)
    }

    /// Sets how closes are priced from now on and saves the choice.
    pub fn set_pricing(
        &mut self,
        ledger: &mut Ledger,
        pricing: FlattenPricing,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StopControlError> {
        if let FlattenPricing::BoundedLimit { operator_note, .. } = &pricing {
            if operator_note.trim().is_empty() {
                return Err(StopControlError::MissingBoundedLimitNote);
            }
        }
        if self.pricing != pricing {
            self.pricing = pricing;
            self.persist(ledger, now_utc)?;
        }
        Ok(())
    }

    /// Reads unfinished sessions as they were last saved.
    ///
    /// A loaded session may name queued orders that no longer exist in memory. Every method that
    /// acts on a session first compares it with the ledger, so that is safe; use
    /// [`super::recover_account`] at startup to do it for the whole account.
    pub fn load_active(ledger: &Ledger, account_id: &str) -> Result<Vec<Self>, StopControlError> {
        ledger
            .load_flatten_sessions_json(account_id, true)?
            .iter()
            .map(|raw| Ok(serde_json::from_str(raw).map_err(StorageError::Serde)?))
            .collect()
    }

    /// Brings every leg into line with the ledger row of its close order. Never sends anything.
    pub fn sync_with_ledger(
        &mut self,
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StopControlError> {
        self.verify_executor(executor)?;
        if self.status == FlattenStatus::Completed {
            return Ok(());
        }
        let before = self.legs.clone();
        for leg in self.legs.values_mut() {
            sync_leg(leg, executor, ledger, now_utc)?;
        }
        if self.legs != before {
            self.persist(ledger, now_utc)?;
        }
        Ok(())
    }

    /// Moves legs out of (or back into) `WaitingForCancels` from the ledger (`P0-C`).
    ///
    /// A tracked order is released only when its own row is terminal; a missing row proves nothing
    /// and keeps the leg waiting. Legs that already have a close order are left alone.
    pub fn refresh_barriers(
        &mut self,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<Vec<String>, StopControlError> {
        if self.status == FlattenStatus::Completed {
            return Ok(Vec::new());
        }
        let open = ledger.load_open_orders(&self.account_id, self.mode)?;
        let mut ready_legs = Vec::new();
        for (key, leg) in &mut self.legs {
            let previously: &[Uuid] = match &leg.phase {
                FlattenLegPhase::WaitingForCancels { tracked_order_ids } => tracked_order_ids,
                FlattenLegPhase::Ready => &[],
                _ => continue,
            };
            let mut tracked = Vec::new();
            for id in previously {
                let row = ledger.find_by_internal_id(*id)?;
                if row.is_none_or(|o| !o.state.is_terminal()) {
                    tracked.push(*id);
                }
            }
            for o in open.iter().filter(|o| leg.conflicts_with(o)) {
                if !tracked.contains(&o.internal_id) {
                    tracked.push(o.internal_id);
                }
            }
            if tracked.is_empty() {
                leg.phase = FlattenLegPhase::Ready;
                ready_legs.push(key.clone());
            } else {
                leg.phase = FlattenLegPhase::WaitingForCancels {
                    tracked_order_ids: tracked,
                };
            }
        }
        self.persist(ledger, now_utc)?;
        Ok(ready_legs)
    }

    /// Creates and queues a close order for every `Ready` leg. Does not send anything; call
    /// `AccountExecutor::dispatch_ready` and then [`Self::apply_execution_events`].
    ///
    /// Safe to call repeatedly. A leg refused by the same rules as last time is reported but gets
    /// no new order row, and a leg whose closes keep failing waits longer between attempts.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_ready_legs(
        &mut self,
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        fresh_positions: &[PositionEntry],
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        pricing: &FlattenPricing,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<FlattenSubmitSummary, StopControlError> {
        if self.status == FlattenStatus::Completed {
            return Err(StopControlError::FlattenAlreadyCompleted {
                flatten_id: self.flatten_id,
            });
        }
        executor.ensure_recovered()?;
        self.set_pricing(ledger, pricing.clone(), now_utc)?;
        self.sync_with_ledger(executor, ledger, now_utc)?;

        let mut queued_legs = Vec::new();
        let mut blocked_or_warn_legs = Vec::new();
        let ready: Vec<String> = self
            .legs
            .iter()
            .filter(|(_, l)| l.phase == FlattenLegPhase::Ready)
            .map(|(k, _)| k.clone())
            .collect();
        for key in ready {
            let leg = self.legs[&key].clone();
            // A leg missing from the snapshot stays Ready: absence does not prove it is flat.
            let Some(net_qty) = leg.net_quantity(fresh_positions) else {
                continue;
            };
            if net_qty == 0 {
                self.settle_flat_leg(&key, executor, ledger, now_utc, now_mono)?;
                self.persist(ledger, now_utc)?;
                continue;
            }
            let req = self.close_request(&key, &leg, net_qty, pricing, state_provider, now_utc)?;
            if let Some(reason) =
                self.hold_reason(&key, net_qty, &req, state_provider, config, now_mono)
            {
                blocked_or_warn_legs.push((key, reason));
                continue;
            }
            let (id, side, quantity) = (req.internal_id, req.side, req.quantity);

            // Saved first, so a crash at any later point still knows which order to look for.
            self.set_phase(
                &key,
                FlattenLegPhase::IntentPersisted {
                    intent_internal_id: id,
                    side,
                    quantity,
                },
            );
            self.persist(ledger, now_utc)?;

            let result = executor.submit(
                ledger,
                ExecutionCommand::Place(Box::new(req)),
                state_provider,
                config,
                now_mono,
            );
            match result {
                Ok(SubmissionReceipt::Queued { .. }) => queued_legs.push((key.clone(), id)),
                Ok(
                    SubmissionReceipt::RiskBlocked { evaluation, .. }
                    | SubmissionReceipt::WarnRequiresConfirm { evaluation, .. },
                ) => blocked_or_warn_legs.push((key.clone(), evaluation.summary_reason())),
                Ok(other) => {
                    return Err(ExecutionError::InvalidCommand(format!(
                        "unexpected receipt for a Flatten close: {other:?}"
                    ))
                    .into())
                }
                // A full queue affects this leg only; the others may still be handled.
                Err(ExecutionError::RateLimit(e)) => {
                    blocked_or_warn_legs.push((key.clone(), e.to_string()));
                }
                Err(e) => {
                    // The leg keeps its intent; the next sync resolves it from the ledger.
                    return Err(e.into());
                }
            }
            if let Some(leg) = self.legs.get_mut(&key) {
                sync_leg(leg, executor, ledger, now_utc)?;
            }
            self.persist(ledger, now_utc)?;
        }
        self.seal_if_complete(ledger, now_utc)?;

        Ok(FlattenSubmitSummary {
            flatten_id: self.flatten_id,
            queued_legs,
            blocked_or_warn_legs,
            still_waiting_legs: self
                .legs
                .iter()
                .filter(|(_, l)| matches!(l.phase, FlattenLegPhase::WaitingForCancels { .. }))
                .map(|(k, _)| k.clone())
                .collect(),
        })
    }

    /// Applies dispatch results to the legs they belong to, matched by `internal_id`.
    ///
    /// Acknowledged and ambiguous closes become `Submitted`, even if saving the order failed.
    /// Closes the broker certainly does not hold go back to `Ready`.
    pub fn apply_execution_events(
        &mut self,
        ledger: &mut Ledger,
        events: &[ExecutionEvent],
        now_utc: DateTime<Utc>,
    ) -> FlattenApplyResult {
        if self.status == FlattenStatus::Completed {
            return FlattenApplyResult::default();
        }
        let mut updated_legs = Vec::new();
        for ev in events {
            let Some(ev_id) = ev.internal_id() else {
                continue;
            };
            let Some((key, leg, side, quantity)) = self.legs.iter_mut().find_map(|(k, l)| {
                let (id, side, quantity) = l.phase.intent()?;
                (id == ev_id).then_some((k, l, side, quantity))
            }) else {
                continue;
            };
            let submitted = |broker_order_id: Option<String>, ledger_error: &Option<String>| {
                FlattenLegPhase::Submitted {
                    intent_internal_id: ev_id,
                    ambiguous_unknown: broker_order_id.is_none(),
                    broker_order_id,
                    side,
                    quantity,
                    post_broker_ledger_error: ledger_error.clone(),
                }
            };
            leg.phase = match ev {
                ExecutionEvent::Acknowledged {
                    broker_order_id,
                    ledger_error,
                    ..
                } => submitted(Some(broker_order_id.clone()), ledger_error),
                ExecutionEvent::AmbiguousUnknown { ledger_error, .. } => {
                    submitted(None, ledger_error)
                }
                // The row could not be closed. Keep the intent so the next sync closes it before a
                // new close is created.
                ExecutionEvent::DroppedAtDequeue {
                    ledger_error: Some(_),
                    ..
                } => continue,
                ExecutionEvent::RateLimitedNotAccepted { .. }
                | ExecutionEvent::Rejected { .. }
                | ExecutionEvent::DroppedAtDequeue { .. } => FlattenLegPhase::Ready,
                ExecutionEvent::RateLimitedWaiting { .. } => continue,
            };
            updated_legs.push(key.clone());
        }
        let persist_error = if updated_legs.is_empty() {
            None
        } else {
            self.persist(ledger, now_utc).err().map(|e| e.to_string())
        };
        FlattenApplyResult {
            updated_legs,
            persist_error,
        }
    }

    /// Checks legs against broker positions and completes the session when nothing is left to do.
    ///
    /// For a flat position with a close order that could still execute, the order is withdrawn if
    /// unsent or cancelled if live, and the leg waits for the ledger to show it closed. A close
    /// that ended part-filled goes back to `Ready` once the position matches what it filled.
    ///
    /// With [`PositionSnapshotScope::Complete`], a missing row counts as zero for a leg whose close
    /// was sent.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_positions(
        &mut self,
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        positions: &[PositionEntry],
        scope: PositionSnapshotScope,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<FlattenStatus, StopControlError> {
        if self.status == FlattenStatus::Completed {
            return Ok(FlattenStatus::Completed);
        }
        self.sync_with_ledger(executor, ledger, now_utc)?;
        let keys: Vec<String> = self.legs.keys().cloned().collect();
        for key in keys {
            let leg = &self.legs[&key];
            if matches!(
                leg.phase,
                FlattenLegPhase::PositionVerifiedFlat | FlattenLegPhase::WaitingForCancels { .. }
            ) {
                continue;
            }
            let was_sent = matches!(leg.phase, FlattenLegPhase::Submitted { .. });
            match leg.net_quantity(positions) {
                Some(0) => self.settle_flat_leg(&key, executor, ledger, now_utc, now_mono)?,
                None if scope == PositionSnapshotScope::Complete && was_sent => {
                    self.settle_flat_leg(&key, executor, ledger, now_utc, now_mono)?;
                }
                Some(net) if was_sent && part_filled_remainder(leg, ledger)? == Some(net) => {
                    self.set_phase(&key, FlattenLegPhase::Ready);
                }
                _ => {}
            }
        }
        self.persist(ledger, now_utc)?;
        self.seal_if_complete(ledger, now_utc)?;
        Ok(self.status)
    }

    /// The position is zero. Marks the leg flat if nothing can still execute on it; otherwise
    /// removes or cancels what can and leaves the leg open.
    fn settle_flat_leg(
        &mut self,
        key: &str,
        executor: &mut AccountExecutor<'_>,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<(), StopControlError> {
        let leg = self.legs[key].clone();
        let own_close = leg.phase.intent_internal_id();
        if let Some(id) = own_close {
            let order = executor.withdraw_unsent(
                ledger,
                id,
                "FlattenWithdrawn",
                "Position is already flat",
                now_utc,
            )?;
            if let Some(mut order) = order.filter(|o| !o.state.is_terminal()) {
                if order.state.is_live_on_exchange() && !order.in_flight.pending_cancel {
                    executor.cancel_order_emergency(
                        ledger,
                        &mut order,
                        "FlattenSurplusClose",
                        "Position is already flat",
                        now_utc,
                        now_mono,
                        CancelSave::BestEffort,
                    )?;
                }
                return Ok(());
            }
        }
        let others: Vec<Uuid> = ledger
            .load_open_orders(&self.account_id, self.mode)?
            .iter()
            .filter(|o| leg.conflicts_with(o))
            .map(|o| o.internal_id)
            .collect();
        self.set_phase(
            key,
            if others.is_empty() {
                FlattenLegPhase::PositionVerifiedFlat
            } else {
                FlattenLegPhase::WaitingForCancels {
                    tracked_order_ids: others,
                }
            },
        );
        Ok(())
    }

    /// Why a close for this leg should not be created now, or `None` to go ahead.
    fn hold_reason(
        &mut self,
        key: &str,
        net_qty: i64,
        req: &RiskEvaluationRequest,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Option<String> {
        let retry = self.retries.entry(key.to_string()).or_default();
        if retry.net_quantity != net_qty {
            *retry = LegRetry {
                net_quantity: net_qty,
                ..LegRetry::default()
            };
        }
        if let Some(at) = retry.not_before.filter(|at| req.now_utc < *at) {
            return Some(format!(
                "earlier closes did not execute; next attempt at {}",
                at.to_rfc3339()
            ));
        }
        let evaluation = RiskGate::evaluate(
            req,
            &state_provider.portfolio_snapshot(req.now_utc),
            &state_provider.market_snapshot(
                req.exchange,
                &req.tradingsymbol,
                req.now_utc,
                now_mono,
            ),
            config,
        );
        let refused_by: Vec<RuleId> = evaluation
            .rules
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    RuleStatus::Block | RuleStatus::WarnRequiresConfirm
                )
            })
            .map(|r| r.rule_id)
            .collect();
        if refused_by.is_empty() {
            retry.refused_by.clear();
            retry.record_attempt(req.now_utc);
            return None;
        }
        let already_recorded = retry.refused_by == refused_by;
        retry.refused_by = refused_by;
        // The first refusal goes through admission, which records the decision in the ledger.
        already_recorded.then(|| evaluation.summary_reason())
    }

    fn close_request(
        &self,
        key: &str,
        leg: &FlattenLegState,
        net_qty: i64,
        pricing: &FlattenPricing,
        state_provider: &dyn ExecutionStateProvider,
        now_utc: DateTime<Utc>,
    ) -> Result<RiskEvaluationRequest, StopControlError> {
        let (order_type, price, market_protection, overrides) = match pricing {
            FlattenPricing::Market { market_protection } => (
                OrderType::Market,
                None,
                Some(*market_protection),
                RiskOverrides {
                    // Operator already confirmed Flatten (STP-2); never let RSK-7 stall a Flatten
                    // close behind a protective exit that was just cancelled within the 3s window.
                    confirm_duplicate: true,
                    override_note: Some("Operator confirmed Flatten (STP-2)".into()),
                    ..RiskOverrides::default()
                },
            ),
            FlattenPricing::BoundedLimit {
                prices,
                operator_note,
            } => {
                let symbol_key = format!(
                    "{}:{}",
                    leg.exchange,
                    leg.tradingsymbol.trim().to_ascii_uppercase()
                );
                let price = prices
                    .get(key)
                    .or_else(|| prices.get(&symbol_key))
                    .copied()
                    .ok_or_else(|| StopControlError::MissingBoundedLimitPrice {
                        leg_key: key.to_string(),
                    })?;
                (
                    OrderType::Limit,
                    Some(price),
                    None,
                    RiskOverrides {
                        confirm_limit_band: true,
                        confirm_duplicate: true,
                        confirm_stale_manual_limit: true,
                        confirm_market_closed: false,
                        confirm_mod_warn: true,
                        override_note: Some(operator_note.clone()),
                    },
                )
            }
        };
        let meta = state_provider.instrument_meta(leg.exchange, &leg.tradingsymbol);
        let (underlying, is_option, contract_multiplier) = match meta {
            Some(m) => (
                m.underlying,
                m.is_option,
                if m.contract_multiplier > Decimal::ZERO {
                    m.contract_multiplier
                } else {
                    Decimal::ONE
                },
            ),
            None => (
                leg.tradingsymbol.clone(),
                leg.tradingsymbol.ends_with("CE") || leg.tradingsymbol.ends_with("PE"),
                Decimal::ONE,
            ),
        };
        let internal_id = Uuid::now_v7();
        Ok(RiskEvaluationRequest {
            internal_id,
            request_id: Some(format!("flat-{}-{internal_id}", self.flatten_id)),
            account_id: self.account_id.clone(),
            mode: self.mode,
            source: OrderSource::Ui,
            role: OrderRole::Flatten,
            exchange: leg.exchange,
            tradingsymbol: leg.tradingsymbol.clone(),
            instrument_token: leg.instrument_token,
            underlying,
            is_option,
            contract_multiplier,
            side: if net_qty > 0 { Side::Sell } else { Side::Buy },
            product: leg.product,
            order_type,
            validity: Validity::Day,
            quantity: net_qty.unsigned_abs(),
            price,
            trigger_price: None,
            planned_stop_price: None,
            market_protection,
            estimated_order_margin: Some(Money::ZERO),
            action: RiskAction::NewOrder,
            overrides,
            now_utc,
        })
    }

    fn verify_executor(&self, executor: &AccountExecutor<'_>) -> Result<(), StopControlError> {
        executor
            .context()
            .verify_scope(&self.account_id, self.mode)
            .map_err(StopControlError::WrongExecutor)
    }

    fn set_phase(&mut self, key: &str, phase: FlattenLegPhase) {
        if let Some(leg) = self.legs.get_mut(key) {
            leg.phase = phase;
        }
    }

    fn seal_if_complete(
        &mut self,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StopControlError> {
        if self
            .legs
            .values()
            .all(|l| l.phase == FlattenLegPhase::PositionVerifiedFlat)
        {
            self.status = FlattenStatus::Completed;
            self.persist(ledger, now_utc)?;
        }
        Ok(())
    }

    fn persist(
        &mut self,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StopControlError> {
        self.updated_utc = now_utc;
        let json = serde_json::to_string(self).map_err(StorageError::Serde)?;
        ledger.save_flatten_session_state(
            self.flatten_id,
            &self.account_id,
            self.mode,
            self.status.as_db_str(),
            &json,
            self.created_utc,
            now_utc,
        )?;
        Ok(())
    }
}

impl FlattenLegState {
    fn conflicts_with(&self, order: &Order) -> bool {
        conflicts_with(order, self.exchange, &self.tradingsymbol, self.product)
    }

    /// Net quantity for this leg, or `None` if the snapshot has no row for it.
    fn net_quantity(&self, positions: &[PositionEntry]) -> Option<i64> {
        positions
            .iter()
            .filter(|p| {
                p.exchange == self.exchange
                    && p.product == self.product
                    && p.tradingsymbol
                        .eq_ignore_ascii_case(self.tradingsymbol.trim())
            })
            .map(|p| p.quantity)
            .reduce(|a, b| a + b)
    }
}

/// Whether Flatten may trade against this row. Delivery stock cannot be held short: a negative
/// `CNC` row records shares sold out of holdings, and "closing" it would buy them back.
fn is_closable(position: &PositionEntry) -> bool {
    position.quantity > 0 || (position.quantity < 0 && position.product != Product::CNC)
}

/// Whether an order could still execute on this instrument and product. Drafts cannot.
fn conflicts_with(
    order: &Order,
    exchange: Exchange,
    tradingsymbol: &str,
    product: Product,
) -> bool {
    !order.state.is_terminal()
        && order.state != OrderState::Draft
        && order.exchange == exchange
        && order.product == product
        && order
            .tradingsymbol
            .eq_ignore_ascii_case(tradingsymbol.trim())
}

/// Sets a leg's phase from the ledger row of its close order.
fn sync_leg(
    leg: &mut FlattenLegState,
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    now_utc: DateTime<Utc>,
) -> Result<(), StopControlError> {
    let Some((id, side, quantity)) = leg.phase.intent() else {
        return Ok(());
    };
    if executor.is_queued(id) {
        leg.phase = FlattenLegPhase::Queued {
            intent_internal_id: id,
            side,
            quantity,
        };
        return Ok(());
    }
    // Not in the queue: if the row is still unsent, nothing will ever send it, so close it.
    let order = executor.withdraw_unsent(
        ledger,
        id,
        "FlattenWithdrawn",
        "Close order is no longer queued",
        now_utc,
    )?;
    let already_submitted = matches!(leg.phase, FlattenLegPhase::Submitted { .. });
    match order.map(|o| (o.state, o.broker_order_id)) {
        // Never admitted, or certainly not executed: safe to create a new close.
        None | Some((OrderState::Blocked | OrderState::NotFilled, _)) => {
            leg.phase = FlattenLegPhase::Ready;
        }
        // Keep the richer in-memory result, such as an acknowledgement that could not be saved.
        Some((OrderState::Submitting | OrderState::Unknown { .. }, _)) if already_submitted => {}
        Some((state, broker_order_id)) => {
            let post_broker_ledger_error = match &leg.phase {
                FlattenLegPhase::Submitted {
                    post_broker_ledger_error,
                    ..
                } => post_broker_ledger_error.clone(),
                _ => None,
            };
            leg.phase = FlattenLegPhase::Submitted {
                intent_internal_id: id,
                broker_order_id,
                side,
                quantity,
                ambiguous_unknown: matches!(
                    state,
                    OrderState::Submitting | OrderState::Unknown { .. }
                ),
                post_broker_ledger_error,
            };
        }
    }
    Ok(())
}

/// Signed position left by a close that ended part-filled, or `None` if it has not ended that way.
fn part_filled_remainder(
    leg: &FlattenLegState,
    ledger: &Ledger,
) -> Result<Option<i64>, StopControlError> {
    let Some((id, side, _)) = leg.phase.intent() else {
        return Ok(None);
    };
    Ok(ledger
        .find_by_internal_id(id)?
        .filter(|o| o.state == OrderState::PartiallyCancelled)
        .map(|o| {
            let left = o.quantity.saturating_sub(o.filled_quantity) as i64;
            match side {
                Side::Sell => left,
                Side::Buy => -left,
            }
        }))
}

pub fn leg_key(exchange: Exchange, tradingsymbol: &str, product: Product) -> String {
    format!(
        "{exchange}:{}:{product:?}",
        tradingsymbol.trim().to_ascii_uppercase()
    )
}
