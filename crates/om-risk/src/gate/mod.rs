//! Synchronous, fail-closed Pre-Trade Risk Gate (`RSK-1..11`, `ADR-11`, `ADR-19`).
//!
//! Architectural guarantees:
//! - Single ordered rule pipeline (`rules.rs`) with strongly typed `RuleId` enum.
//! - **Approval stays inside the crate:** `RiskGate::evaluate` is a pure public function, but the
//!   `ApprovedOrder` it can lead to is crate-private. Other crates can ask what the gate thinks;
//!   only `AccountExecutor` can turn an approval into a queued order (`P0-1`).
//! - **Mixed limit-change split & durability:** `RiskConfigManager` applies every tightened field
//!   immediately while queuing ONLY loosened fields for the next IST trading day (`P1-6`, #15),
//!   and persists both active and pending limits in SQLite (`risk_config_state`, Migration 003, #16).

pub mod rules;
pub mod types;

pub use rules::{compute_strictly_risk_reducing, is_product_valid_for_exchange};
pub use types::{
    HoldingPositionSummary, PendingRiskUpdate, RecentOrderSignature, RiskAction,
    RiskDecisionOutcome, RiskEvaluationRequest, RiskEvaluationResult, RiskMarketSnapshot,
    RiskOverrides, RiskPortfolioSnapshot, RuleId, RuleOutcome, RuleStatus, SymbolPositionSummary,
    WorkingOrderSummary,
};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use om_broker::{market_hours_status_ist, MarketCalendar, MarketHoursStatus};
use om_domain::config::ConfigError;
use om_domain::{Exchange, LimitChangeEffect, OmConfig, RiskConfig};
use om_storage::{Ledger, RiskDecisionRecord, StorageError, WriteOutcome};
use serde::{Deserialize, Serialize};
use std::time::Instant;
use uuid::Uuid;

/// Limits fixed when an order is first approved and saved with that decision.
///
/// Later checks may only be stricter. Recovery reads these back instead of deriving new ones, so a
/// restart or a configuration change cannot relax them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdmissionConstraints {
    pub approved_utc: DateTime<Utc>,
    pub expires_utc: DateTime<Utc>,
    /// The order was approved because it reduces a position, and may only ever do that.
    pub must_reduce_risk: bool,
}

/// Proof that the Risk Gate passed one exact request (`P0-1`).
///
/// Fields are private to this module. It is built only by `RiskGate::evaluate_and_approve`, or by
/// [`ApprovedOrder::restore`] from what that call saved, so an approval cannot be edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovedOrder {
    request: RiskEvaluationRequest,
    constraints: AdmissionConstraints,
    approved_mono: Instant,
}

impl ApprovedOrder {
    /// Rebuilds the original approval from its saved decision. `Err` says why the order cannot be
    /// shown to be within its original constraints.
    pub fn restore(
        snapshot_json: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Stored {
            request: RiskEvaluationRequest,
            admission: Option<AdmissionConstraints>,
        }
        let stored: Stored = serde_json::from_str(snapshot_json).map_err(|e| e.to_string())?;
        let constraints = stored
            .admission
            .ok_or("the saved decision has no admission constraints")?;
        let approved_mono = (now_utc - constraints.approved_utc)
            .to_std()
            .ok()
            .and_then(|age| now_mono.checked_sub(age))
            .ok_or("the time since approval cannot be proved")?;
        Ok(Self {
            request: stored.request,
            constraints,
            approved_mono,
        })
    }

    pub fn request(&self) -> &RiskEvaluationRequest {
        &self.request
    }

    pub fn constraints(&self) -> &AdmissionConstraints {
        &self.constraints
    }

    pub fn approved_mono(&self) -> Instant {
        self.approved_mono
    }
}

/// Outcome of `RiskGate::evaluate_and_approve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateAdmission {
    Approved {
        approved: Box<ApprovedOrder>,
        evaluation: Box<RiskEvaluationResult>,
        decision_record: Box<RiskDecisionRecord>,
    },
    NotApproved {
        evaluation: Box<RiskEvaluationResult>,
        decision_record: Box<RiskDecisionRecord>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredActiveRisk {
    WithBaseline {
        active: Box<RiskConfig>,
        baseline_default: Box<RiskConfig>,
    },
    Legacy(Box<RiskConfig>),
}

/// Enforces asymmetric risk-limit changes (`RSK-1..11` policy) with SQLite durability (#15, #16, `P1-6`):
/// - Tightened fields take effect immediately (even inside a mixed update!).
/// - Loosened fields are queued for the next IST trading day.
/// - Persists active & pending state to SQLite `risk_config_state` (Migration 003) so restarts
///   never drop queued next-day limit changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskConfigManager {
    active: OmConfig,
    baseline_default: RiskConfig,
    pending_next_day: Option<PendingRiskUpdate>,
}

impl RiskConfigManager {
    pub fn new(config: OmConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        let baseline_default = config.risk.clone();
        Ok(Self {
            active: config,
            baseline_default,
            pending_next_day: None,
        })
    }

    /// Loads persisted active & queued risk limits from SQLite (if present), applies due rollovers,
    /// AND merges any limits tightened in `default_config` (`defaults.toml`) since the last save
    /// immediately without clobbering deliberate next-day operator loosenings (#13).
    pub fn load_from_ledger(
        default_config: OmConfig,
        ledger: &Ledger,
        account_id: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, StorageError> {
        default_config
            .validate()
            .map_err(|e| StorageError::Domain(e.to_string()))?;
        let mut mgr = Self {
            active: default_config.clone(),
            baseline_default: default_config.risk.clone(),
            pending_next_day: None,
        };
        if let Some(row) = ledger.load_risk_config_state(account_id)? {
            let stored: StoredActiveRisk = serde_json::from_str(&row.active_risk_json)?;
            let (active_risk, saved_baseline) = match stored {
                StoredActiveRisk::WithBaseline {
                    active,
                    baseline_default,
                } => (*active, Some(*baseline_default)),
                StoredActiveRisk::Legacy(active) => (*active, None),
            };
            let mut candidate = mgr.active.clone();
            candidate.risk = active_risk;
            candidate
                .validate()
                .map_err(|e| StorageError::Domain(e.to_string()))?;
            mgr.active = candidate;

            if let (Some(date_str), Some(pending_json)) =
                (row.pending_effective_ist_date, row.pending_risk_json)
            {
                let effective_ist_date = NaiveDate::parse_from_str(&date_str, "%Y-%m-%d")
                    .map_err(|e| StorageError::Domain(format!("invalid pending date: {e}")))?;
                let proposed_risk: RiskConfig = serde_json::from_str(&pending_json)?;
                let mut pend_cand = mgr.active.clone();
                pend_cand.risk = proposed_risk.clone();
                pend_cand
                    .validate()
                    .map_err(|e| StorageError::Domain(e.to_string()))?;
                mgr.pending_next_day = Some(PendingRiskUpdate {
                    effective_ist_date,
                    proposed_risk,
                    queued_utc: now_utc,
                });
            }
            mgr.rollover_if_due(now_utc);

            // #13: If defaults.toml tightened any limit compared to the saved baseline default
            // (or compared to active for legacy rows), apply those stricter bounds immediately!
            if let Some(old_def) = saved_baseline {
                mgr.active.risk = OmConfig::apply_tightened_defaults(
                    &mgr.active.risk,
                    &old_def,
                    &default_config.risk,
                );
                if let Some(pending) = &mut mgr.pending_next_day {
                    pending.proposed_risk = OmConfig::apply_tightened_defaults(
                        &pending.proposed_risk,
                        &old_def,
                        &default_config.risk,
                    );
                }
            } else {
                let (tightened_active, _, _) =
                    OmConfig::split_risk_change(&mgr.active.risk, &default_config.risk);
                mgr.active.risk = tightened_active;
                if let Some(pending) = &mut mgr.pending_next_day {
                    let (tightened_pending, _, _) =
                        OmConfig::split_risk_change(&pending.proposed_risk, &default_config.risk);
                    pending.proposed_risk = tightened_pending;
                }
            }
            mgr.baseline_default = default_config.risk.clone();
        }
        Ok(mgr)
    }

    /// Saves current active & pending risk limits durably into SQLite (`risk_config_state`, #16).
    pub fn save_to_ledger(
        &self,
        ledger: &mut Ledger,
        account_id: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let active_json = serde_json::to_string(&StoredActiveRisk::WithBaseline {
            active: Box::new(self.active.risk.clone()),
            baseline_default: Box::new(self.baseline_default.clone()),
        })?;
        let (pending_date, pending_json) = match &self.pending_next_day {
            Some(p) => (
                Some(p.effective_ist_date.format("%Y-%m-%d").to_string()),
                Some(serde_json::to_string(&p.proposed_risk)?),
            ),
            None => (None, None),
        };
        ledger.save_risk_config_state(
            account_id,
            &active_json,
            pending_date.as_deref(),
            pending_json.as_deref(),
            now_utc,
        )
    }

    pub fn active(&self) -> &OmConfig {
        &self.active
    }

    pub fn pending_next_day(&self) -> Option<&PendingRiskUpdate> {
        self.pending_next_day.as_ref()
    }

    /// Proposes a new `RiskConfig`. Splits mixed updates field-by-field (`OmConfig::split_risk_change`)
    /// so every tightened field applies IMMEDIATELY while ONLY loosened fields queue for the next
    /// IST trading day (`P1-6`, #15).
    pub fn propose_risk_change(
        &mut self,
        proposed: RiskConfig,
        now_utc: DateTime<Utc>,
        calendar: Option<&MarketCalendar>,
    ) -> Result<LimitChangeEffect, ConfigError> {
        let mut candidate = self.active.clone();
        candidate.risk = proposed.clone();
        candidate.validate()?;

        let (immediate_risk, queued_risk, effect) =
            OmConfig::split_risk_change(&self.active.risk, &proposed);
        match effect {
            LimitChangeEffect::Unchanged => {
                self.pending_next_day = None;
            }
            LimitChangeEffect::ImmediateTightening => {
                self.active.risk = immediate_risk;
                self.pending_next_day = None;
            }
            LimitChangeEffect::QueuedNextTradingDay => {
                let effective_ist_date = next_ist_trading_date(now_utc, calendar);
                self.pending_next_day = queued_risk.map(|r| PendingRiskUpdate {
                    effective_ist_date,
                    proposed_risk: r,
                    queued_utc: now_utc,
                });
            }
            LimitChangeEffect::MixedTighteningAppliedLooseningQueued => {
                self.active.risk = immediate_risk;
                let effective_ist_date = next_ist_trading_date(now_utc, calendar);
                self.pending_next_day = queued_risk.map(|r| PendingRiskUpdate {
                    effective_ist_date,
                    proposed_risk: r,
                    queued_utc: now_utc,
                });
            }
        }
        Ok(effect)
    }

    /// Promotes any queued next-day risk update once IST date reaches `effective_ist_date`.
    pub fn rollover_if_due(&mut self, now_utc: DateTime<Utc>) -> bool {
        let today_ist = now_utc.with_timezone(&rules::ist_offset()).date_naive();
        if let Some(pending) = &self.pending_next_day {
            if today_ist >= pending.effective_ist_date {
                let update = self.pending_next_day.take().unwrap();
                self.active.risk = update.proposed_risk;
                return true;
            }
        }
        false
    }
}

fn next_ist_trading_date(now_utc: DateTime<Utc>, calendar: Option<&MarketCalendar>) -> NaiveDate {
    let mut date = now_utc
        .with_timezone(&rules::ist_offset())
        .date_naive()
        .succ_opt()
        .expect("next calendar date");
    let cal = calendar.cloned().unwrap_or_default();
    for _ in 0..14 {
        let noon_ist = date
            .and_hms_opt(12, 0, 0)
            .expect("valid noon time")
            .and_local_timezone(rules::ist_offset())
            .single()
            .expect("unambiguous IST")
            .with_timezone(&Utc);
        if !matches!(
            market_hours_status_ist(Exchange::NSE, noon_ist, &cal),
            MarketHoursStatus::Closed
        ) {
            return date;
        }
        date = date.succ_opt().expect("next calendar date");
    }
    date
}

/// Pure, synchronous, fail-closed Risk Gate (`RSK-1..11`).
pub struct RiskGate;

impl RiskGate {
    /// Evaluates every hard invariant and `RSK-1..11` synchronously in a deterministic ordered list.
    pub fn evaluate(
        req: &RiskEvaluationRequest,
        portfolio: &RiskPortfolioSnapshot,
        market: &RiskMarketSnapshot,
        config: &OmConfig,
    ) -> RiskEvaluationResult {
        let mut out = Vec::with_capacity(20);
        if let Err(err) = config.validate() {
            out.push(RuleOutcome {
                rule_id: RuleId::CfgValid,
                status: RuleStatus::Block,
                detail: format!("invalid risk configuration (fail-closed): {err}"),
            });
            return RiskEvaluationResult {
                outcome: RiskDecisionOutcome::Block,
                is_strictly_risk_reducing: false,
                trigger_auto_halt: false,
                reserved_exposure: om_domain::Money::ZERO,
                reserved_margin: om_domain::Money::ZERO,
                incremental_margin: om_domain::Money::ZERO,
                rules: out,
            };
        }

        let ctx = rules::EvalContext::build(req, portfolio, market, config);

        // Ordered pre-rules & RSK-1..11 pipeline
        rules::eval_basic_params(&ctx, &mut out);
        out.push(rules::eval_product_exchange(&ctx));
        if let Some(mp) = rules::eval_market_protection(&ctx) {
            out.push(mp);
        }
        if let Some(mc) = rules::eval_mod_cap(&ctx) {
            out.push(mc);
        }
        out.push(rules::eval_halt_state(&ctx));
        out.push(rules::eval_symbol_held(&ctx));
        if let Some(bc) = rules::eval_bod_capital(&ctx) {
            out.push(bc);
        }

        out.push(rules::eval_rsk1_order_size(&ctx));
        out.push(rules::eval_rsk2_limit_band(&ctx));
        out.push(rules::eval_rsk3_risk_to_stop(&ctx));
        let (rsk4, trigger_auto_halt) = rules::eval_rsk4_daily_loss(&ctx);
        out.push(rsk4);
        rules::eval_rsk5_margin_utilisation(&ctx, &mut out);
        out.push(rules::eval_rsk6_underlying_exposure(&ctx));
        out.push(rules::eval_rsk7_duplicate(&ctx));
        out.push(rules::eval_rsk8_rate_limit_trace(&ctx));
        out.push(rules::eval_rsk9_daily_count(&ctx));
        out.push(rules::eval_rsk10_staleness(&ctx));
        out.push(rules::eval_rsk11_restrictions(&ctx));

        let outcome = aggregate_outcome(&out);
        RiskEvaluationResult {
            outcome,
            is_strictly_risk_reducing: ctx.is_strictly_risk_reducing,
            trigger_auto_halt,
            reserved_exposure: ctx.reserved_exposure,
            reserved_margin: ctx.reserved_margin,
            incremental_margin: ctx.incremental_margin,
            rules: out,
        }
    }

    /// Evaluates the Risk Gate against both the snapshot AND live SQLite halt/integrity state,
    /// constructing the audit `RiskDecisionRecord` and an `ApprovedOrder` ONLY when
    /// `outcome == RiskDecisionOutcome::Pass`.
    pub(crate) fn evaluate_and_approve(
        ledger: &Ledger,
        req: RiskEvaluationRequest,
        portfolio: &RiskPortfolioSnapshot,
        market: &RiskMarketSnapshot,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<GateAdmission, StorageError> {
        let persisted_halted =
            ledger.is_integrity_failed() || ledger.is_account_halted(&req.account_id)?;
        let mut effective_portfolio = portfolio.clone();
        effective_portfolio.is_halted = portfolio.is_halted || persisted_halted;

        let evaluation = Self::evaluate(&req, &effective_portfolio, market, config);
        let admission = (evaluation.outcome == RiskDecisionOutcome::Pass).then(|| {
            let ttl = Duration::seconds(config.risk.queue_ttl_secs as i64);
            AdmissionConstraints {
                approved_utc: req.now_utc,
                expires_utc: req.now_utc + ttl,
                must_reduce_risk: evaluation.is_strictly_risk_reducing,
            }
        });
        let decision_record = Box::new(build_decision_record(
            &req,
            &effective_portfolio,
            market,
            &evaluation,
            admission
                .as_ref()
                .filter(|_| matches!(req.action, RiskAction::NewOrder)),
        )?);
        let evaluation = Box::new(evaluation);

        if let Some(constraints) = admission {
            Ok(GateAdmission::Approved {
                approved: Box::new(ApprovedOrder {
                    request: req,
                    constraints,
                    approved_mono: now_mono,
                }),
                evaluation,
                decision_record,
            })
        } else {
            Ok(GateAdmission::NotApproved {
                evaluation,
                decision_record,
            })
        }
    }
}

/// `admission` is set only for the decision that admits an order, never for a later re-check.
pub(crate) fn build_decision_record(
    req: &RiskEvaluationRequest,
    effective_portfolio: &RiskPortfolioSnapshot,
    market: &RiskMarketSnapshot,
    result: &RiskEvaluationResult,
    admission: Option<&AdmissionConstraints>,
) -> Result<RiskDecisionRecord, StorageError> {
    let rules_json = serde_json::to_string(&result.rules)?;
    let snapshot_json = serde_json::to_string(&serde_json::json!({
        "request": req,
        "admission": admission,
        "account_id": req.account_id,
        "mode": req.mode,
        "exchange": req.exchange,
        "tradingsymbol": req.tradingsymbol,
        "side": req.side,
        "product": req.product,
        "order_type": req.order_type,
        "quantity": req.quantity,
        "contract_multiplier": req.contract_multiplier.to_string(),
        "is_strictly_risk_reducing": result.is_strictly_risk_reducing,
        "trigger_auto_halt": result.trigger_auto_halt,
        "reserved_exposure": result.reserved_exposure,
        "reserved_margin": result.reserved_margin,
        "bod_capital": effective_portfolio.bod_capital,
        "is_halted": effective_portfolio.is_halted,
        "realised_pnl": effective_portfolio.realised_pnl,
        "unrealised_pnl": effective_portfolio.unrealised_pnl,
        "orders_today_count": effective_portfolio.orders_today_count,
        "last_price": market.last_price,
        "tick_freshness": market.tick_freshness,
    }))?;

    Ok(RiskDecisionRecord {
        decision_id: Uuid::now_v7(),
        internal_id: req.internal_id,
        result: result.outcome.as_db_str().to_string(),
        rules_json,
        snapshot_json,
        override_note: req
            .overrides
            .override_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        decided_utc: req.now_utc,
    })
}

/// Original order intent for idempotency checks, including drafts that never passed the gate.
/// Keep the decision JSON format private to this crate.
pub fn original_placement(
    ledger: &Ledger,
    id: uuid::Uuid,
) -> Result<Option<RiskEvaluationRequest>, StorageError> {
    ledger
        .load_initial_decision_snapshot(id)?
        .as_deref()
        .map(request_from_decision_snapshot)
        .transpose()
}

/// Reads back the exact request stored by [`build_decision_record`].
pub(crate) fn request_from_decision_snapshot(
    snapshot_json: &str,
) -> Result<RiskEvaluationRequest, StorageError> {
    #[derive(Deserialize)]
    struct Stored {
        request: RiskEvaluationRequest,
    }
    Ok(serde_json::from_str::<Stored>(snapshot_json)?.request)
}

fn aggregate_outcome(rules: &[RuleOutcome]) -> RiskDecisionOutcome {
    if rules.iter().any(|r| r.status == RuleStatus::Block) {
        RiskDecisionOutcome::Block
    } else if rules
        .iter()
        .any(|r| r.status == RuleStatus::WarnRequiresConfirm)
    {
        RiskDecisionOutcome::WarnRequiresConfirm
    } else {
        RiskDecisionOutcome::Pass
    }
}
