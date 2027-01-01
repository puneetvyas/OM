use crate::instrument::Exchange;
use chrono::NaiveTime;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to parse TOML config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid configuration value: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmConfig {
    pub general: GeneralConfig,
    pub broker: BrokerSection,
    pub risk: RiskConfig,
    pub operations: OperationsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
    pub tick_retention_days: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerSection {
    pub zerodha_limits: ZerodhaLimitsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZerodhaLimitsConfig {
    pub max_orders_per_sec: u32,
    pub max_orders_per_min: u32,
    pub max_orders_per_day: u32,
    pub max_modifications_per_order: u8,
    pub modification_warn_at: u8,
    pub max_ws_instruments_per_conn: u32,
}

/// User-configured restricted trading window in IST (`RSK-11`).
///
/// Interval semantics are half-open `[start_ist, end_ist)` so adjacent windows
/// (e.g., `09:15-09:20` and `09:20-09:30`) compose cleanly without boundary overlap.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestrictedTimeWindow {
    /// Inclusive start time in IST (`HH:MM`, 24-hour).
    pub start_ist: String,
    /// Exclusive end time in IST (`HH:MM`, 24-hour; must be strictly greater than `start_ist`).
    pub end_ist: String,
    /// Optional exchange filter; `None` applies across all exchanges.
    #[serde(default)]
    pub exchange: Option<Exchange>,
}

impl RestrictedTimeWindow {
    pub fn parse_bounds(&self) -> Result<(NaiveTime, NaiveTime), ConfigError> {
        let start = NaiveTime::parse_from_str(self.start_ist.trim(), "%H:%M").map_err(|e| {
            ConfigError::Validation(format!(
                "invalid restricted_hours start_ist '{}': {e}",
                self.start_ist
            ))
        })?;
        let end = NaiveTime::parse_from_str(self.end_ist.trim(), "%H:%M").map_err(|e| {
            ConfigError::Validation(format!(
                "invalid restricted_hours end_ist '{}': {e}",
                self.end_ist
            ))
        })?;
        if end <= start {
            return Err(ConfigError::Validation(format!(
                "restricted_hours end_ist ({}) must be strictly after start_ist ({})",
                self.end_ist, self.start_ist
            )));
        }
        Ok((start, end))
    }

    pub fn contains_ist(
        &self,
        exchange: Exchange,
        ist_time: NaiveTime,
    ) -> Result<bool, ConfigError> {
        let (start, end) = self.parse_bounds()?;
        if let Some(ex) = self.exchange {
            if ex != exchange {
                return Ok(false);
            }
        }
        Ok(ist_time >= start && ist_time < end)
    }
}

/// Longest time any setting may ask for: one day. Date arithmetic cannot overflow below it, and a
/// longer wait would outlast the trading day it protects.
pub const MAX_TIMER_SECS: u64 = 24 * 60 * 60;

fn default_max_margin_snapshot_age_secs() -> u64 {
    300
}

/// Risk limits. Also saved as JSON in the ledger, where unknown fields are refused too: removing or
/// renaming a field here needs a migration of `risk_config_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskConfig {
    #[serde(with = "rust_decimal::serde::str")]
    pub max_order_size_pct_capital: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_limit_band_equity_pct: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_limit_band_options_pct: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_risk_to_stop_pct_capital: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_daily_loss_pct_capital: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_margin_utilisation_pct: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_single_underlying_pct_capital: Decimal,
    pub duplicate_order_window_secs: u64,
    pub internal_max_orders_per_sec: u32,
    pub queue_ttl_secs: u64,
    pub internal_max_orders_per_day: u32,
    pub stale_price_threshold_secs: u64,
    /// Maximum permissible age of a margin snapshot before `RSK-5` fails closed (default 300s).
    #[serde(default = "default_max_margin_snapshot_age_secs")]
    pub max_margin_snapshot_age_secs: u64,
    pub consecutive_reject_halt_threshold: u32,
    pub unknown_escalation_secs: u64,
    pub restricted_symbols: Vec<String>,
    pub restricted_products: Vec<String>,
    /// Optional IST trading-hour blackout windows (`RSK-11`).
    #[serde(default)]
    pub restricted_hours: Vec<RestrictedTimeWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationsConfig {
    pub clock_warn_drift_ms: u64,
    pub clock_halt_automation_drift_ms: u64,
    pub reconcile_open_orders_interval_secs: u64,
    /// Idle duration (seconds) after which trading locks until explicitly unlocked (`SEC-2`).
    pub idle_lock_timeout_secs: u64,
}

/// Asymmetric risk-limit change rule: tightening applies immediately; loosening waits for next trading day.
/// For mixed updates, tightened fields apply immediately while ONLY loosened fields queue for next day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitChangeEffect {
    Unchanged,
    ImmediateTightening,
    QueuedNextTradingDay,
    MixedTighteningAppliedLooseningQueued,
}

fn require_pct(name: &str, v: Decimal, max: Decimal) -> Result<(), ConfigError> {
    if v <= Decimal::ZERO || v > max {
        return Err(ConfigError::Validation(format!(
            "{name} must be in (0, {max}], got {v}"
        )));
    }
    Ok(())
}

impl OmConfig {
    pub fn from_toml_str(src: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(src)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let h100 = Decimal::from(100);
        require_pct(
            "max_order_size_pct_capital",
            self.risk.max_order_size_pct_capital,
            h100,
        )?;
        require_pct(
            "max_limit_band_equity_pct",
            self.risk.max_limit_band_equity_pct,
            h100,
        )?;
        require_pct(
            "max_limit_band_options_pct",
            self.risk.max_limit_band_options_pct,
            h100,
        )?;
        require_pct(
            "max_risk_to_stop_pct_capital",
            self.risk.max_risk_to_stop_pct_capital,
            h100,
        )?;
        require_pct(
            "max_daily_loss_pct_capital",
            self.risk.max_daily_loss_pct_capital,
            h100,
        )?;
        require_pct(
            "max_margin_utilisation_pct",
            self.risk.max_margin_utilisation_pct,
            h100,
        )?;
        require_pct(
            "max_single_underlying_pct_capital",
            self.risk.max_single_underlying_pct_capital,
            h100,
        )?;

        if self.risk.internal_max_orders_per_sec == 0
            || self.risk.internal_max_orders_per_sec > self.broker.zerodha_limits.max_orders_per_sec
        {
            return Err(ConfigError::Validation(
                "internal_max_orders_per_sec must be in 1..=max_orders_per_sec".into(),
            ));
        }
        if self.risk.internal_max_orders_per_day == 0
            || self.risk.internal_max_orders_per_day > self.broker.zerodha_limits.max_orders_per_day
        {
            return Err(ConfigError::Validation(
                "internal_max_orders_per_day must be in 1..=max_orders_per_day".into(),
            ));
        }
        for (name, secs) in [
            (
                "duplicate_order_window_secs",
                self.risk.duplicate_order_window_secs,
            ),
            ("queue_ttl_secs", self.risk.queue_ttl_secs),
            (
                "stale_price_threshold_secs",
                self.risk.stale_price_threshold_secs,
            ),
            (
                "max_margin_snapshot_age_secs",
                self.risk.max_margin_snapshot_age_secs,
            ),
            ("unknown_escalation_secs", self.risk.unknown_escalation_secs),
            (
                "reconcile_open_orders_interval_secs",
                self.operations.reconcile_open_orders_interval_secs,
            ),
            (
                "idle_lock_timeout_secs",
                self.operations.idle_lock_timeout_secs,
            ),
        ] {
            if !(1..=MAX_TIMER_SECS).contains(&secs) {
                return Err(ConfigError::Validation(format!(
                    "{name} must be in 1..={MAX_TIMER_SECS}, got {secs}"
                )));
            }
        }
        if self.risk.consecutive_reject_halt_threshold == 0
            || self.general.tick_retention_days == 0
            || self.broker.zerodha_limits.max_ws_instruments_per_conn == 0
        {
            return Err(ConfigError::Validation(
                "thresholds and retention must be > 0".into(),
            ));
        }
        if self.broker.zerodha_limits.modification_warn_at
            >= self.broker.zerodha_limits.max_modifications_per_order
        {
            return Err(ConfigError::Validation(
                "modification_warn_at must be strictly below max_modifications_per_order".into(),
            ));
        }
        for sym in &self.risk.restricted_symbols {
            if sym.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "restricted_symbols must not contain empty entries".into(),
                ));
            }
        }
        for prod in &self.risk.restricted_products {
            let p = prod.trim().to_ascii_uppercase();
            if !matches!(p.as_str(), "CNC" | "MIS" | "NRML") {
                return Err(ConfigError::Validation(format!(
                    "restricted_products contains unsupported product '{prod}' (expected CNC, MIS, or NRML)"
                )));
            }
        }
        for window in &self.risk.restricted_hours {
            window.parse_bounds()?;
        }
        Ok(())
    }

    /// Classifies whether moving from `current` to `proposed` risk limits is a tightening or loosening.
    /// Checks EVERY risk field (including `restricted_hours` minute-by-minute per exchange) so no
    /// loosening can ever sneak through as immediate tightening.
    pub fn classify_risk_change(current: &RiskConfig, proposed: &RiskConfig) -> LimitChangeEffect {
        if current == proposed {
            return LimitChangeEffect::Unchanged;
        }
        let proposed_syms: Vec<String> = proposed
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        let removed_symbol = current
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .any(|s| !proposed_syms.contains(&s));

        let proposed_prods: Vec<String> = proposed
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .collect();
        let removed_product = current
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .any(|p| !proposed_prods.contains(&p));

        let removed_restricted_hour =
            has_loosened_restricted_hours(&current.restricted_hours, &proposed.restricted_hours);

        let loosened = proposed.max_order_size_pct_capital > current.max_order_size_pct_capital
            || proposed.max_limit_band_equity_pct > current.max_limit_band_equity_pct
            || proposed.max_limit_band_options_pct > current.max_limit_band_options_pct
            || proposed.max_risk_to_stop_pct_capital > current.max_risk_to_stop_pct_capital
            || proposed.max_daily_loss_pct_capital > current.max_daily_loss_pct_capital
            || proposed.max_margin_utilisation_pct > current.max_margin_utilisation_pct
            || proposed.max_single_underlying_pct_capital
                > current.max_single_underlying_pct_capital
            || proposed.duplicate_order_window_secs < current.duplicate_order_window_secs
            || proposed.internal_max_orders_per_sec > current.internal_max_orders_per_sec
            || proposed.queue_ttl_secs > current.queue_ttl_secs
            || proposed.internal_max_orders_per_day > current.internal_max_orders_per_day
            || proposed.stale_price_threshold_secs > current.stale_price_threshold_secs
            || proposed.max_margin_snapshot_age_secs > current.max_margin_snapshot_age_secs
            || proposed.consecutive_reject_halt_threshold
                > current.consecutive_reject_halt_threshold
            || proposed.unknown_escalation_secs > current.unknown_escalation_secs
            || removed_symbol
            || removed_product
            || removed_restricted_hour;

        if loosened {
            LimitChangeEffect::QueuedNextTradingDay
        } else {
            LimitChangeEffect::ImmediateTightening
        }
    }

    /// Splits a proposed `RiskConfig` update field-by-field so mixed updates never delay tightening:
    /// - `immediate_active`: merges every tightened field (and added restrictions) into `current`.
    /// - `queued_next_day`: `Some(proposed)` whenever ANY field loosened, so loosened fields take
    ///   effect on the next IST trading day while tightened fields take effect right now.
    pub fn split_risk_change(
        current: &RiskConfig,
        proposed: &RiskConfig,
    ) -> (RiskConfig, Option<RiskConfig>, LimitChangeEffect) {
        if current == proposed {
            return (current.clone(), None, LimitChangeEffect::Unchanged);
        }

        let mut immediate = current.clone();
        let mut any_tightened = false;
        let mut any_loosened = false;

        macro_rules! lower_is_tighter {
            ($field:ident) => {
                if proposed.$field < current.$field {
                    immediate.$field = proposed.$field;
                    any_tightened = true;
                } else if proposed.$field > current.$field {
                    any_loosened = true;
                }
            };
        }
        macro_rules! higher_is_tighter {
            ($field:ident) => {
                if proposed.$field > current.$field {
                    immediate.$field = proposed.$field;
                    any_tightened = true;
                } else if proposed.$field < current.$field {
                    any_loosened = true;
                }
            };
        }

        lower_is_tighter!(max_order_size_pct_capital);
        lower_is_tighter!(max_limit_band_equity_pct);
        lower_is_tighter!(max_limit_band_options_pct);
        lower_is_tighter!(max_risk_to_stop_pct_capital);
        lower_is_tighter!(max_daily_loss_pct_capital);
        lower_is_tighter!(max_margin_utilisation_pct);
        lower_is_tighter!(max_single_underlying_pct_capital);
        higher_is_tighter!(duplicate_order_window_secs);
        lower_is_tighter!(internal_max_orders_per_sec);
        lower_is_tighter!(queue_ttl_secs);
        lower_is_tighter!(internal_max_orders_per_day);
        lower_is_tighter!(stale_price_threshold_secs);
        lower_is_tighter!(max_margin_snapshot_age_secs);
        lower_is_tighter!(consecutive_reject_halt_threshold);
        lower_is_tighter!(unknown_escalation_secs);

        // Restricted symbols: union applies immediately; removals wait for next day.
        let cur_syms_upper: Vec<String> = current
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        let prop_syms_upper: Vec<String> = proposed
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        for s in &proposed.restricted_symbols {
            let up = s.trim().to_ascii_uppercase();
            if !cur_syms_upper.contains(&up) {
                immediate.restricted_symbols.push(s.clone());
                any_tightened = true;
            }
        }
        if cur_syms_upper.iter().any(|s| !prop_syms_upper.contains(s)) {
            any_loosened = true;
        }

        // Restricted products: union applies immediately; removals wait for next day.
        let cur_prods_upper: Vec<String> = current
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .collect();
        let prop_prods_upper: Vec<String> = proposed
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .collect();
        for p in &proposed.restricted_products {
            let up = p.trim().to_ascii_uppercase();
            if !cur_prods_upper.contains(&up) {
                immediate.restricted_products.push(p.clone());
                any_tightened = true;
            }
        }
        if cur_prods_upper
            .iter()
            .any(|p| !prop_prods_upper.contains(p))
        {
            any_loosened = true;
        }

        // Restricted hours: union applies immediately if any new minutes covered; removals wait.
        let loosened_hours =
            has_loosened_restricted_hours(&current.restricted_hours, &proposed.restricted_hours);
        let tightened_hours =
            has_loosened_restricted_hours(&proposed.restricted_hours, &current.restricted_hours);
        if tightened_hours {
            for w in &proposed.restricted_hours {
                if !immediate.restricted_hours.contains(w) {
                    immediate.restricted_hours.push(w.clone());
                }
            }
            any_tightened = true;
        }
        if loosened_hours {
            any_loosened = true;
        }

        match (any_tightened, any_loosened) {
            (false, false) => (immediate, None, LimitChangeEffect::Unchanged),
            (true, false) => (
                proposed.clone(),
                None,
                LimitChangeEffect::ImmediateTightening,
            ),
            (false, true) => (
                current.clone(),
                Some(proposed.clone()),
                LimitChangeEffect::QueuedNextTradingDay,
            ),
            (true, true) => (
                immediate,
                Some(proposed.clone()),
                LimitChangeEffect::MixedTighteningAppliedLooseningQueued,
            ),
        }
    }

    /// Merges ONLY fields where `new_default` became strictly tighter than `old_default` onto
    /// `current`. Unchanged fields in `defaults.toml` NEVER clobber deliberate next-day
    /// operator loosenings that already rolled over.
    pub fn apply_tightened_defaults(
        current: &RiskConfig,
        old_default: &RiskConfig,
        new_default: &RiskConfig,
    ) -> RiskConfig {
        let mut out = current.clone();
        macro_rules! tighten_lower {
            ($field:ident) => {
                if new_default.$field < old_default.$field && new_default.$field < out.$field {
                    out.$field = new_default.$field;
                }
            };
        }
        macro_rules! tighten_higher {
            ($field:ident) => {
                if new_default.$field > old_default.$field && new_default.$field > out.$field {
                    out.$field = new_default.$field;
                }
            };
        }

        tighten_lower!(max_order_size_pct_capital);
        tighten_lower!(max_limit_band_equity_pct);
        tighten_lower!(max_limit_band_options_pct);
        tighten_lower!(max_risk_to_stop_pct_capital);
        tighten_lower!(max_daily_loss_pct_capital);
        tighten_lower!(max_margin_utilisation_pct);
        tighten_lower!(max_single_underlying_pct_capital);
        tighten_higher!(duplicate_order_window_secs);
        tighten_lower!(internal_max_orders_per_sec);
        tighten_lower!(queue_ttl_secs);
        tighten_lower!(internal_max_orders_per_day);
        tighten_lower!(stale_price_threshold_secs);
        tighten_lower!(max_margin_snapshot_age_secs);
        tighten_lower!(consecutive_reject_halt_threshold);
        tighten_lower!(unknown_escalation_secs);

        let old_syms: Vec<String> = old_default
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        let cur_syms: Vec<String> = out
            .restricted_symbols
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        for s in &new_default.restricted_symbols {
            let up = s.trim().to_ascii_uppercase();
            if !old_syms.contains(&up) && !cur_syms.contains(&up) {
                out.restricted_symbols.push(s.clone());
            }
        }

        let old_prods: Vec<String> = old_default
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .collect();
        let cur_prods: Vec<String> = out
            .restricted_products
            .iter()
            .map(|p| p.trim().to_ascii_uppercase())
            .collect();
        for p in &new_default.restricted_products {
            let up = p.trim().to_ascii_uppercase();
            if !old_prods.contains(&up) && !cur_prods.contains(&up) {
                out.restricted_products.push(p.clone());
            }
        }

        if has_loosened_restricted_hours(
            &new_default.restricted_hours,
            &old_default.restricted_hours,
        ) {
            for w in &new_default.restricted_hours {
                if !out.restricted_hours.contains(w) {
                    out.restricted_hours.push(w.clone());
                }
            }
        }
        out
    }
}

/// Checks minute-by-minute across all 6 exchanges whether any previously restricted IST minute
/// becomes unrestricted under `proposed` (immune to merged/split window formatting).
fn has_loosened_restricted_hours(
    current: &[RestrictedTimeWindow],
    proposed: &[RestrictedTimeWindow],
) -> bool {
    if current.is_empty() {
        return false;
    }
    const ALL_EXCHANGES: [Exchange; 6] = [
        Exchange::NSE,
        Exchange::BSE,
        Exchange::NFO,
        Exchange::BFO,
        Exchange::CDS,
        Exchange::MCX,
    ];
    let cur_parsed: Vec<(Option<Exchange>, u32, u32)> = current
        .iter()
        .filter_map(|w| {
            let (s, e) = w.parse_bounds().ok()?;
            Some((
                w.exchange,
                chrono::Timelike::num_seconds_from_midnight(&s) / 60,
                chrono::Timelike::num_seconds_from_midnight(&e) / 60,
            ))
        })
        .collect();

    let mut prop_parsed = Vec::with_capacity(proposed.len());
    for w in proposed {
        let Ok((s, e)) = w.parse_bounds() else {
            // Invalid proposed window must never be classified as ImmediateTightening.
            return true;
        };
        prop_parsed.push((
            w.exchange,
            chrono::Timelike::num_seconds_from_midnight(&s) / 60,
            chrono::Timelike::num_seconds_from_midnight(&e) / 60,
        ));
    }

    for ex in ALL_EXCHANGES {
        for minute in 0..1440u32 {
            let restricted_now = cur_parsed.iter().any(|(w_ex, s, e)| {
                (w_ex.is_none() || *w_ex == Some(ex)) && minute >= *s && minute < *e
            });
            if restricted_now {
                let restricted_next = prop_parsed.iter().any(|(w_ex, s, e)| {
                    (w_ex.is_none() || *w_ex == Some(ex)) && minute >= *s && minute < *e
                });
                if !restricted_next {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_defaults_and_detects_all_loosenings() {
        let raw = include_str!("../../../config/defaults.toml");
        let mut cfg = OmConfig::from_toml_str(raw).expect("defaults.toml must be valid");
        cfg.risk.restricted_symbols = vec!["NSE:YESBANK".into()];

        // Clearing restricted_symbols is a loosening!
        let mut cleared = cfg.risk.clone();
        cleared.restricted_symbols.clear();
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &cleared),
            LimitChangeEffect::QueuedNextTradingDay
        );

        // Raising reject threshold to 500 is a loosening!
        let mut rej = cfg.risk.clone();
        rej.consecutive_reject_halt_threshold = 500;
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &rej),
            LimitChangeEffect::QueuedNextTradingDay
        );

        // Lowering duplicate window to 0 is a loosening!
        let mut dup = cfg.risk.clone();
        dup.duplicate_order_window_secs = 0;
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &dup),
            LimitChangeEffect::QueuedNextTradingDay
        );

        // Tightening daily loss + adding restricted symbol is immediate tightening!
        let mut tighter = cfg.risk.clone();
        tighter.max_daily_loss_pct_capital = "2.0".parse().unwrap();
        tighter.restricted_symbols.push("NSE:IDEA".into());
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &tighter),
            LimitChangeEffect::ImmediateTightening
        );
    }

    #[test]
    fn rejects_zero_timers_and_negative_limits() {
        let raw = include_str!("../../../config/defaults.toml");
        let mut no_reconcile = OmConfig::from_toml_str(raw).unwrap();
        no_reconcile.operations.reconcile_open_orders_interval_secs = 0;
        assert!(no_reconcile.validate().is_err());
        let mut neg_loss = OmConfig::from_toml_str(raw).unwrap();
        neg_loss.risk.max_daily_loss_pct_capital = "-3.0".parse().unwrap();
        assert!(neg_loss.validate().is_err());
    }

    #[test]
    fn a_misspelled_risk_setting_is_an_error() {
        let raw = include_str!("../../../config/defaults.toml");
        OmConfig::from_toml_str(raw).unwrap();
        let misspelled = raw.replacen("[risk]", "[risk]\nmax_daily_los_pct_capital = \"1.0\"", 1);
        assert_ne!(misspelled, raw);
        let error = OmConfig::from_toml_str(&misspelled).unwrap_err();
        assert!(error.to_string().contains("max_daily_los_pct_capital"));
    }

    #[test]
    fn a_misspelled_restricted_window_does_not_apply_everywhere() {
        let window = |key: &str| {
            toml::from_str::<RestrictedTimeWindow>(&format!(
                "start_ist = \"09:15\"\nend_ist = \"09:30\"\n{key} = \"NSE\""
            ))
        };
        assert_eq!(window("exchange").unwrap().exchange, Some(Exchange::NSE));
        assert!(window("exchnage").is_err());
    }

    #[test]
    fn timers_are_limited_to_one_day() {
        let raw = include_str!("../../../config/defaults.toml");
        type Timer = fn(&mut OmConfig) -> &mut u64;
        let timers: [Timer; 6] = [
            |c| &mut c.risk.duplicate_order_window_secs,
            |c| &mut c.risk.queue_ttl_secs,
            |c| &mut c.risk.stale_price_threshold_secs,
            |c| &mut c.risk.max_margin_snapshot_age_secs,
            |c| &mut c.risk.unknown_escalation_secs,
            |c| &mut c.operations.reconcile_open_orders_interval_secs,
        ];
        for (n, timer) in timers.into_iter().enumerate() {
            for (value, allowed) in [
                (0, false),
                (1, true),
                (MAX_TIMER_SECS, true),
                (MAX_TIMER_SECS + 1, false),
                (i64::MAX as u64, false),
                (u64::MAX, false),
            ] {
                let mut config = OmConfig::from_toml_str(raw).unwrap();
                *timer(&mut config) = value;
                assert_eq!(config.validate().is_ok(), allowed, "timer {n} = {value}");
            }
        }
    }

    #[test]
    fn validates_and_classifies_restricted_hours_windows() {
        let raw = include_str!("../../../config/defaults.toml");
        let mut cfg = OmConfig::from_toml_str(raw).unwrap();
        cfg.risk.restricted_hours = vec![RestrictedTimeWindow {
            start_ist: "09:15".into(),
            end_ist: "09:30".into(),
            exchange: None,
        }];
        cfg.validate().expect("valid restricted window");

        // Widening 09:15-09:30 to 09:15-09:45 is ImmediateTightening.
        let mut widened = cfg.risk.clone();
        widened.restricted_hours = vec![RestrictedTimeWindow {
            start_ist: "09:15".into(),
            end_ist: "09:45".into(),
            exchange: None,
        }];
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &widened),
            LimitChangeEffect::ImmediateTightening
        );

        // Narrowing to 09:20-09:30 or narrowing exchange None -> Some(NSE) is QueuedNextTradingDay.
        let mut narrowed = cfg.risk.clone();
        narrowed.restricted_hours = vec![RestrictedTimeWindow {
            start_ist: "09:20".into(),
            end_ist: "09:30".into(),
            exchange: None,
        }];
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &narrowed),
            LimitChangeEffect::QueuedNextTradingDay
        );

        let mut scoped = cfg.risk.clone();
        scoped.restricted_hours = vec![RestrictedTimeWindow {
            start_ist: "09:15".into(),
            end_ist: "09:30".into(),
            exchange: Some(Exchange::NSE),
        }];
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &scoped),
            LimitChangeEffect::QueuedNextTradingDay
        );

        // Invalid end <= start fails validation.
        let mut bad = cfg.clone();
        bad.risk.restricted_hours = vec![RestrictedTimeWindow {
            start_ist: "09:30".into(),
            end_ist: "09:15".into(),
            exchange: None,
        }];
        assert!(bad.validate().is_err());

        // Unsupported restricted product fails validation.
        let mut bad_prod = cfg.clone();
        bad_prod.risk.restricted_products = vec!["MTF".into()];
        assert!(bad_prod.validate().is_err());
    }
}
