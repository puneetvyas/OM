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
pub struct OmConfig {
    pub general: GeneralConfig,
    pub broker: BrokerSection,
    pub risk: RiskConfig,
    pub operations: OperationsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralConfig {
    pub default_mode: String,
    pub display_timezone: String,
    pub ledger_retention_years: u16,
    pub tick_retention_days: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerSection {
    pub zerodha_limits: ZerodhaLimitsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZerodhaLimitsConfig {
    pub max_orders_per_sec: u32,
    pub max_orders_per_min: u32,
    pub max_orders_per_day: u32,
    pub max_modifications_per_order: u8,
    pub modification_warn_at: u8,
    pub max_quote_requests_per_sec: u32,
    pub max_historical_requests_per_sec: u32,
    pub max_other_requests_per_sec: u32,
    pub max_ws_instruments_per_conn: u32,
    pub max_ws_connections_per_key: u32,
    pub token_expiry_ist: String,
    pub default_market_protection_pct: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub consecutive_reject_halt_threshold: u32,
    pub unknown_escalation_secs: u64,
    pub restricted_symbols: Vec<String>,
    pub restricted_products: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationsConfig {
    pub clock_warn_drift_ms: u64,
    pub clock_halt_automation_drift_ms: u64,
    pub reconcile_open_orders_interval_secs: u64,
    pub idle_lock_minutes: u64,
}

/// Asymmetric risk-limit change rule: tightening applies immediately; loosening waits for next trading day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitChangeEffect {
    Unchanged,
    ImmediateTightening,
    QueuedNextTradingDay,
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
        if self.risk.duplicate_order_window_secs == 0
            || self.risk.queue_ttl_secs == 0
            || self.risk.stale_price_threshold_secs == 0
            || self.risk.consecutive_reject_halt_threshold == 0
            || self.risk.unknown_escalation_secs == 0
        {
            return Err(ConfigError::Validation(
                "risk timers and thresholds must be > 0".into(),
            ));
        }
        if self.broker.zerodha_limits.modification_warn_at
            >= self.broker.zerodha_limits.max_modifications_per_order
        {
            return Err(ConfigError::Validation(
                "modification_warn_at must be strictly below max_modifications_per_order".into(),
            ));
        }
        let mp = self
            .broker
            .zerodha_limits
            .default_market_protection_pct
            .trim();
        if !mp.eq_ignore_ascii_case("auto") {
            let parsed = mp.parse::<Decimal>().map_err(|_| {
                ConfigError::Validation(format!(
                    "default_market_protection_pct must be 'auto' or positive decimal, got '{mp}'"
                ))
            })?;
            if parsed <= Decimal::ZERO || parsed > h100 {
                return Err(ConfigError::Validation(format!(
                    "default_market_protection_pct must be in (0, 100], got '{mp}'"
                )));
            }
        }
        Ok(())
    }

    /// Classifies whether moving from `current` to `proposed` risk limits is a tightening or loosening.
    /// Checks EVERY risk field so no loosening can ever sneak through as immediate tightening.
    pub fn classify_risk_change(current: &RiskConfig, proposed: &RiskConfig) -> LimitChangeEffect {
        if current == proposed {
            return LimitChangeEffect::Unchanged;
        }
        let removed_symbol = current
            .restricted_symbols
            .iter()
            .any(|s| !proposed.restricted_symbols.contains(s));
        let removed_product = current
            .restricted_products
            .iter()
            .any(|p| !proposed.restricted_products.contains(p));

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
            || proposed.consecutive_reject_halt_threshold
                > current.consecutive_reject_halt_threshold
            || proposed.unknown_escalation_secs > current.unknown_escalation_secs
            || removed_symbol
            || removed_product;

        if loosened {
            LimitChangeEffect::QueuedNextTradingDay
        } else {
            LimitChangeEffect::ImmediateTightening
        }
    }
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
    fn rejects_invalid_market_protection_and_negative_limits() {
        let raw = include_str!("../../../config/defaults.toml");
        for bad_mp in ["0", "0.0", "-1", "abc", "105"] {
            let mut cfg = OmConfig::from_toml_str(raw).unwrap();
            cfg.broker.zerodha_limits.default_market_protection_pct = bad_mp.into();
            assert!(cfg.validate().is_err(), "expected error for mp={bad_mp}");
        }
        let mut neg_loss = OmConfig::from_toml_str(raw).unwrap();
        neg_loss.risk.max_daily_loss_pct_capital = "-3.0".parse().unwrap();
        assert!(neg_loss.validate().is_err());
    }
}
