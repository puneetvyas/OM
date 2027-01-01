//! Strongly typed Risk Gate request, snapshot, rule, and decision types (`RSK-1..11`).

use chrono::{DateTime, NaiveDate, Utc};
use om_broker::{MarginsSnapshot, TickFreshness};
use om_domain::{
    Exchange, MarketProtection, Money, OrderRole, OrderSource, OrderType, Price, Product,
    RiskConfig, Side, TradingMode, Validity,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

fn default_contract_multiplier() -> Decimal {
    Decimal::ONE
}

/// Strongly typed identifier for every pre-rule and `RSK-1..11` check (no magic string IDs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuleId {
    #[serde(rename = "CFG-VALID")]
    CfgValid,
    #[serde(rename = "ORD-QTY")]
    OrdQty,
    #[serde(rename = "ORD-SYM")]
    OrdSym,
    #[serde(rename = "ORD-PRICE")]
    OrdPrice,
    #[serde(rename = "PROD-VALID")]
    ProdValid,
    #[serde(rename = "MKT-PROT")]
    MktProt,
    #[serde(rename = "MOD-CAP")]
    ModCap,
    #[serde(rename = "HALT-STATE")]
    HaltState,
    #[serde(rename = "SYM-HELD")]
    SymHeld,
    #[serde(rename = "BOD-CAP")]
    BodCap,
    #[serde(rename = "MARGIN-FRESH")]
    MarginFresh,
    #[serde(rename = "RSK-1")]
    Rsk1,
    #[serde(rename = "RSK-2")]
    Rsk2,
    #[serde(rename = "RSK-3")]
    Rsk3,
    #[serde(rename = "RSK-4")]
    Rsk4,
    #[serde(rename = "RSK-5")]
    Rsk5,
    #[serde(rename = "RSK-6")]
    Rsk6,
    #[serde(rename = "RSK-7")]
    Rsk7,
    #[serde(rename = "RSK-8")]
    Rsk8,
    #[serde(rename = "RSK-9")]
    Rsk9,
    #[serde(rename = "RSK-10")]
    Rsk10,
    #[serde(rename = "RSK-11")]
    Rsk11,
}

impl RuleId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CfgValid => "CFG-VALID",
            Self::OrdQty => "ORD-QTY",
            Self::OrdSym => "ORD-SYM",
            Self::OrdPrice => "ORD-PRICE",
            Self::ProdValid => "PROD-VALID",
            Self::MktProt => "MKT-PROT",
            Self::ModCap => "MOD-CAP",
            Self::HaltState => "HALT-STATE",
            Self::SymHeld => "SYM-HELD",
            Self::BodCap => "BOD-CAP",
            Self::MarginFresh => "MARGIN-FRESH",
            Self::Rsk1 => "RSK-1",
            Self::Rsk2 => "RSK-2",
            Self::Rsk3 => "RSK-3",
            Self::Rsk4 => "RSK-4",
            Self::Rsk5 => "RSK-5",
            Self::Rsk6 => "RSK-6",
            Self::Rsk7 => "RSK-7",
            Self::Rsk8 => "RSK-8",
            Self::Rsk9 => "RSK-9",
            Self::Rsk10 => "RSK-10",
            Self::Rsk11 => "RSK-11",
        }
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pending risk-limit loosening queued to activate on the next IST trading day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRiskUpdate {
    pub effective_ist_date: NaiveDate,
    pub proposed_risk: RiskConfig,
    pub queued_utc: DateTime<Utc>,
}

/// Whether the Risk Gate is evaluating a brand-new order or an in-place modification (`ADR-11`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskAction {
    NewOrder,
    ModifyOrder {
        existing_quantity: u64,
        existing_filled_quantity: u64,
        existing_mod_count: u8,
        /// Worst-case exposure already reserved by this order before the modify.
        existing_reserved_exposure: Money,
        /// Margin already reserved by this order before the modify.
        existing_reserved_margin: Money,
    },
}

/// Explicit operator confirmations for warning-level risk checks (`RSK-2`, `RSK-7`, `RSK-10`).
/// Automated sources (`OrderSource::is_automated()`) cannot interactively confirm warnings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskOverrides {
    pub confirm_limit_band: bool,
    pub confirm_duplicate: bool,
    pub confirm_stale_manual_limit: bool,
    pub confirm_market_closed: bool,
    pub confirm_mod_warn: bool,
    pub override_note: Option<String>,
}

impl RiskOverrides {
    /// Accepts every warning. For an operator who has been shown them.
    pub fn accept_all(override_note: Option<String>) -> Self {
        Self {
            confirm_limit_band: true,
            confirm_duplicate: true,
            confirm_stale_manual_limit: true,
            confirm_market_closed: true,
            confirm_mod_warn: true,
            override_note,
        }
    }

    /// Accepts nothing; warnings still stop the order.
    pub fn accept_none(override_note: Option<String>) -> Self {
        Self {
            override_note,
            ..Self::default()
        }
    }

    pub fn has_note(&self) -> bool {
        self.override_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
    }
}

/// Order intent submitted to `RiskGate::evaluate` / `RiskGate::evaluate_and_approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskEvaluationRequest {
    pub internal_id: Uuid,
    pub request_id: Option<String>,
    pub account_id: String,
    pub mode: TradingMode,
    pub source: OrderSource,
    pub role: OrderRole,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    /// Underlying root symbol used to aggregate `RSK-6` exposure (e.g., `"INFY"`, `"NIFTY"`).
    pub underlying: String,
    /// `true` for options (`CE`/`PE`) so `RSK-2` applies the 20% options band instead of 3% equity.
    pub is_option: bool,
    /// Unit multiplier per traded quantity (default `1`; e.g., `100` for MCX CRUDEOIL barrels/lot,
    /// `1000` for CDS USDINR). Applied to `RSK-3` risk-to-stop and notional calculations (#14).
    #[serde(
        default = "default_contract_multiplier",
        with = "rust_decimal::serde::str"
    )]
    pub contract_multiplier: Decimal,
    pub side: Side,
    pub product: Product,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    /// Optional protective stop price used to compute `RSK-3` risk-to-stop per trade.
    pub planned_stop_price: Option<Price>,
    pub market_protection: Option<MarketProtection>,
    /// Margin required for this order (required for F&O/CDS/MCX and MIS; optional for CNC equity).
    pub estimated_order_margin: Option<Money>,
    pub action: RiskAction,
    pub overrides: RiskOverrides,
    pub now_utc: DateTime<Utc>,
}

/// Open position summary for Risk Gate exposure and exit-reduction checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolPositionSummary {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub underlying: String,
    pub product: Product,
    /// Signed net quantity (`> 0` long, `< 0` short).
    pub net_qty: i64,
    /// Current exposure measured consistently with `RSK-1`/`RSK-6` (equity notional or F&O margin).
    pub exposure: Money,
}

/// Sellable delivery holding summary (`CNC`) so exits against Demat holdings are recognized as risk-reducing (#8/#10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingPositionSummary {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub underlying: String,
    /// Total sellable delivery quantity (`quantity + t1_quantity`).
    pub quantity: u64,
}

/// Non-terminal working order summary (uses `Order::max_remaining_quantity()` per `ADR-11`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingOrderSummary {
    pub internal_id: Uuid,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub underlying: String,
    pub side: Side,
    pub product: Product,
    pub max_remaining_qty: u64,
    pub reserved_exposure: Money,
}

/// Recent submitted order signature for `RSK-7` duplicate-order detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentOrderSignature {
    pub internal_id: Uuid,
    pub request_id: Option<String>,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub quantity: u64,
    pub submitted_utc: DateTime<Utc>,
}

/// Portfolio state snapshot evaluated synchronously by `RiskGate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskPortfolioSnapshot {
    pub bod_capital: Money,
    pub is_halted: bool,
    /// Symbols currently held by an escalated `Unknown` order (`ADR-10`).
    pub held_unknown_symbols: Vec<(Exchange, String)>,
    pub realised_pnl: Money,
    pub unrealised_pnl: Money,
    pub margins: Option<MarginsSnapshot>,
    pub net_positions: Vec<SymbolPositionSummary>,
    /// Optional delivery (`CNC`) holdings counted toward long sellable inventory.
    #[serde(default)]
    pub cnc_holdings: Vec<HoldingPositionSummary>,
    pub working_orders: Vec<WorkingOrderSummary>,
    pub orders_today_count: u32,
    pub recent_orders: Vec<RecentOrderSignature>,
}

/// Market data snapshot evaluated synchronously by `RiskGate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskMarketSnapshot {
    pub last_price: Option<Price>,
    /// Dual-clock freshness computed by `StalenessTracker::freshness(token, now_utc, now_mono)`.
    pub tick_freshness: TickFreshness,
}

/// Per-rule evaluation status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleStatus {
    Pass,
    PassExemptExit,
    PassWithOverride,
    WarnRequiresConfirm,
    Block,
}

/// Individual rule audit trace entry stored in `risk_decisions.rules_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleOutcome {
    pub rule_id: RuleId,
    pub status: RuleStatus,
    pub detail: String,
}

/// Aggregate decision returned by `RiskGate::evaluate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskDecisionOutcome {
    Pass,
    WarnRequiresConfirm,
    Block,
}

impl RiskDecisionOutcome {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::WarnRequiresConfirm => "WARN",
            Self::Block => "BLOCK",
        }
    }
}

/// Complete traceable result from `RiskGate::evaluate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskEvaluationResult {
    pub outcome: RiskDecisionOutcome,
    /// `true` iff this order strictly reduces an existing position/holding without risking reversal (`INT-7`).
    pub is_strictly_risk_reducing: bool,
    /// `true` iff daily loss reached/exceeded `RSK-4` threshold — caller MUST invoke `HaltController` (`STP-4`).
    pub trigger_auto_halt: bool,
    /// Worst-case exposure (`max(old, new)` on replace) reserved by this order (`ADR-11`).
    pub reserved_exposure: Money,
    /// Worst-case margin reserved by this order.
    pub reserved_margin: Money,
    /// Incremental margin required beyond already-reserved margin (for dequeue `RSK-5` check).
    pub incremental_margin: Money,
    pub rules: Vec<RuleOutcome>,
}

impl RiskEvaluationResult {
    pub fn rule_status(&self, id: RuleId) -> Option<RuleStatus> {
        self.rules
            .iter()
            .find(|r| r.rule_id == id)
            .map(|r| r.status)
    }

    pub fn blocking_rules(&self) -> Vec<&RuleOutcome> {
        self.rules
            .iter()
            .filter(|r| r.status == RuleStatus::Block)
            .collect()
    }

    pub fn warning_rules(&self) -> Vec<&RuleOutcome> {
        self.rules
            .iter()
            .filter(|r| r.status == RuleStatus::WarnRequiresConfirm)
            .collect()
    }

    pub fn summary_reason(&self) -> String {
        let reasons: Vec<String> = self
            .rules
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    RuleStatus::Block | RuleStatus::WarnRequiresConfirm
                )
            })
            .map(|r| format!("{}: {}", r.rule_id, r.detail))
            .collect();
        if reasons.is_empty() {
            "all risk checks passed".into()
        } else {
            reasons.join("; ")
        }
    }
}
