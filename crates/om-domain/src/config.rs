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

impl OmConfig {
    pub fn from_toml_str(src: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(src)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.risk.internal_max_orders_per_sec > self.broker.zerodha_limits.max_orders_per_sec {
            return Err(ConfigError::Validation(
                "internal_max_orders_per_sec cannot exceed Zerodha regulatory ceiling".into(),
            ));
        }
        if self.broker.zerodha_limits.modification_warn_at
            >= self.broker.zerodha_limits.max_modifications_per_order
        {
            return Err(ConfigError::Validation(
                "modification_warn_at must be strictly below max_modifications_per_order".into(),
            ));
        }
        if self.broker.zerodha_limits.default_market_protection_pct.trim() == "0" {
            return Err(ConfigError::Validation(
                "default_market_protection_pct must never be zero".into(),
            ));
        }
        Ok(())
    }

    /// Classifies whether moving from `current` to `proposed` risk limits is a tightening or loosening.
    pub fn classify_risk_change(current: &RiskConfig, proposed: &RiskConfig) -> LimitChangeEffect {
        if current == proposed {
            return LimitChangeEffect::Unchanged;
        }
        let loosened = proposed.max_order_size_pct_capital > current.max_order_size_pct_capital
            || proposed.max_limit_band_equity_pct > current.max_limit_band_equity_pct
            || proposed.max_limit_band_options_pct > current.max_limit_band_options_pct
            || proposed.max_risk_to_stop_pct_capital > current.max_risk_to_stop_pct_capital
            || proposed.max_daily_loss_pct_capital > current.max_daily_loss_pct_capital
            || proposed.max_margin_utilisation_pct > current.max_margin_utilisation_pct
            || proposed.max_single_underlying_pct_capital
                > current.max_single_underlying_pct_capital
            || proposed.internal_max_orders_per_sec > current.internal_max_orders_per_sec
            || proposed.internal_max_orders_per_day > current.internal_max_orders_per_day
            || proposed.stale_price_threshold_secs > current.stale_price_threshold_secs;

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
    fn loads_repo_defaults_and_enforces_asymmetric_limit_change() {
        let raw = include_str!("../../../config/defaults.toml");
        let cfg = OmConfig::from_toml_str(raw).expect("defaults.toml must be valid");
        assert_eq!(cfg.general.default_mode, "paper");
        assert_eq!(cfg.risk.internal_max_orders_per_sec, 8);
        assert_eq!(cfg.broker.zerodha_limits.max_orders_per_sec, 10);

        let mut tighter = cfg.risk.clone();
        tighter.max_daily_loss_pct_capital = "2.0".parse().unwrap();
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &tighter),
            LimitChangeEffect::ImmediateTightening
        );

        let mut looser = cfg.risk.clone();
        looser.max_daily_loss_pct_capital = "5.0".parse().unwrap();
        assert_eq!(
            OmConfig::classify_risk_change(&cfg.risk, &looser),
            LimitChangeEffect::QueuedNextTradingDay
        );
    }
}
