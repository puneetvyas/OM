use crate::adapter::{BrokerError, MarginsSnapshot, SessionInfo, SessionState};
use crate::instruments::InstrumentMasterDiff;
use crate::session::ist_offset;
use chrono::{DateTime, NaiveDate, Utc};
use om_domain::{OmConfig, TradingMode};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreMarketCheckItem {
    pub id: String,
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
}

impl PreMarketCheckItem {
    fn new(id: &str, label: &str, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreMarketVerdict {
    /// All checks passed cleanly.
    Ready,
    /// Usable, but operator should inspect warnings (e.g., session expiring soon, lot-size diffs, 500ms..2s clock drift).
    ReadyWithWarnings,
    /// One or more required checks failed (session expired, IP mismatch in Live, stale instruments, feed down, margin error).
    Blocked,
    /// Clock drift exceeded `clock_halt_automation_drift_ms` (`NFR-8`): automation MUST remain halted!
    HaltAutomation,
}

/// Complete `ACC-3` / `ACC-6` / `NFR-8` pre-market readiness report surfaced by `tt doctor` & desktop health screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreMarketReport {
    pub checked_utc: DateTime<Utc>,
    pub mode: TradingMode,
    pub verdict: PreMarketVerdict,
    pub halt_automation: bool,
    pub checks: Vec<PreMarketCheckItem>,
}

/// Inputs gathered from broker session, network/IP check, NTP reference clock, SQLite instrument cache,
/// WebSocket staleness tracker, and margins endpoint.
pub struct PreMarketInputs<'a> {
    pub now_utc: DateTime<Utc>,
    pub mode: TradingMode,
    pub config: &'a OmConfig,
    pub session: &'a SessionInfo,
    /// Observed public egress IP (required in `Live` mode per SEBI/Zerodha static IP rules).
    pub observed_egress_ip: Option<&'a str>,
    /// User's registered Zerodha static IPs (up to 2).
    pub registered_static_ips: &'a [String],
    /// Authoritative reference UTC time (e.g., NTP / exchange server clock) for `NFR-8` drift check.
    pub reference_clock_utc: Option<DateTime<Utc>>,
    /// Latest `valid_date` persisted in SQLite `instruments` table (`MKT-1`).
    pub instrument_master_valid_date: Option<NaiveDate>,
    /// Optional diff from today's instrument master refresh (`MKT-1`).
    pub instrument_diff: Option<&'a InstrumentMasterDiff>,
    /// Whether the WebSocket feed has received a recent heartbeat or tick (`MKT-5`).
    pub feed_healthy: bool,
    /// Outcome of live margin fetch (`ACC-3`, `POS-6`).
    pub margins: Result<&'a MarginsSnapshot, &'a BrokerError>,
}

/// Evaluates all 6 `ACC-3` pre-market readiness checks deterministically.
pub fn run_premarket_checks(inputs: &PreMarketInputs<'_>) -> PreMarketReport {
    let mut checks = Vec::with_capacity(6);
    let mut halt_automation = false;

    // 1. Session validity (ACC-2)
    let session_check = match inputs.session.state {
        SessionState::SignedIn => PreMarketCheckItem::new(
            "session",
            "Zerodha Session",
            CheckStatus::Pass,
            inputs.session.message.clone(),
        ),
        SessionState::ExpiringSoon => PreMarketCheckItem::new(
            "session",
            "Zerodha Session",
            CheckStatus::Warn,
            inputs.session.message.clone(),
        ),
        SessionState::Expired
        | SessionState::SignedOutElsewhere
        | SessionState::Unauthenticated => PreMarketCheckItem::new(
            "session",
            "Zerodha Session",
            CheckStatus::Fail,
            inputs.session.message.clone(),
        ),
    };
    checks.push(session_check);

    // 2. Registered static IP check (ACC-3, OD-1: required for Live, informational for Paper)
    let ip_check = match inputs.mode {
        TradingMode::Paper => PreMarketCheckItem::new(
            "static_ip",
            "Registered Static IP",
            CheckStatus::Pass,
            "Paper mode active: static IP check not required (OD-1)",
        ),
        TradingMode::Live => match inputs
            .observed_egress_ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => PreMarketCheckItem::new(
                "static_ip",
                "Registered Static IP",
                CheckStatus::Fail,
                "Unable to determine current egress IP in Live mode",
            ),
            Some(ip) => {
                if inputs
                    .registered_static_ips
                    .iter()
                    .any(|reg| reg.trim() == ip)
                {
                    PreMarketCheckItem::new(
                        "static_ip",
                        "Registered Static IP",
                        CheckStatus::Pass,
                        format!("Egress IP {ip} matches registered Zerodha static IP"),
                    )
                } else {
                    PreMarketCheckItem::new(
                        "static_ip",
                        "Registered Static IP",
                        CheckStatus::Fail,
                        format!(
                            "Egress IP {ip} is NOT in registered static IP list ({:?})",
                            inputs.registered_static_ips
                        ),
                    )
                }
            }
        },
    };
    checks.push(ip_check);

    // 3. NTP / Reference clock drift (NFR-8: <500ms pass, 500..=2000ms warn, >2000ms halt automation)
    let clock_check = match inputs.reference_clock_utc {
        None => PreMarketCheckItem::new(
            "clock_drift",
            "System Clock Drift",
            CheckStatus::Warn,
            "Reference NTP clock unreachable; unable to verify drift",
        ),
        Some(ref_utc) => {
            let drift_ms = (inputs.now_utc - ref_utc).num_milliseconds().unsigned_abs();
            let warn_ms = inputs.config.operations.clock_warn_drift_ms;
            let halt_ms = inputs.config.operations.clock_halt_automation_drift_ms;
            if drift_ms > halt_ms {
                halt_automation = true;
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Fail,
                    format!(
                        "Clock drift {drift_ms}ms exceeds {halt_ms}ms limit — automation HALTED (NFR-8)"
                    ),
                )
            } else if drift_ms >= warn_ms {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Warn,
                    format!("Clock drift {drift_ms}ms exceeds {warn_ms}ms warning threshold"),
                )
            } else {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Pass,
                    format!("Clock drift {drift_ms}ms within {warn_ms}ms threshold"),
                )
            }
        }
    };
    checks.push(clock_check);

    // 4. Instrument master freshness & daily diffs (MKT-1)
    let today_ist = inputs.now_utc.with_timezone(&ist_offset()).date_naive();
    let inst_check = match inputs.instrument_master_valid_date {
        Some(valid_date) if valid_date == today_ist => {
            if let Some(diff) = inputs.instrument_diff.filter(|d| !d.changed.is_empty()) {
                PreMarketCheckItem::new(
                    "instruments",
                    "Instrument Master",
                    CheckStatus::Warn,
                    format!(
                        "Fresh for {today_ist}; {} lot/tick/expiry changes flagged today ({} added, {} removed)",
                        diff.changed.len(),
                        diff.added_tokens.len(),
                        diff.removed_tokens.len()
                    ),
                )
            } else {
                PreMarketCheckItem::new(
                    "instruments",
                    "Instrument Master",
                    CheckStatus::Pass,
                    format!("Instrument master fresh for {today_ist}"),
                )
            }
        }
        Some(old_date) => PreMarketCheckItem::new(
            "instruments",
            "Instrument Master",
            CheckStatus::Fail,
            format!(
                "Instrument master is stale (valid_date={old_date}, today IST={today_ist}); refresh required"
            ),
        ),
        None => PreMarketCheckItem::new(
            "instruments",
            "Instrument Master",
            CheckStatus::Fail,
            "Instrument master cache is empty; download /instruments before trading",
        ),
    };
    checks.push(inst_check);

    // 5. Market data feed connectivity (MKT-5)
    let feed_check = if inputs.feed_healthy {
        PreMarketCheckItem::new(
            "market_feed",
            "Market Data Feed",
            CheckStatus::Pass,
            "WebSocket ticker connected and receiving live heartbeats/ticks",
        )
    } else {
        PreMarketCheckItem::new(
            "market_feed",
            "Market Data Feed",
            CheckStatus::Fail,
            "WebSocket market data feed disconnected or heartbeat timed out",
        )
    };
    checks.push(feed_check);

    // 6. Margin fetch (ACC-3, POS-6)
    let margin_check = match inputs.margins {
        Ok(m) => PreMarketCheckItem::new(
            "margins",
            "Available Margins",
            CheckStatus::Pass,
            format!(
                "Equity cash={}, net={}, utilised={:.1}%",
                m.equity.available_cash,
                m.equity.net_available,
                m.equity.utilisation_pct()
            ),
        ),
        Err(e) => PreMarketCheckItem::new(
            "margins",
            "Available Margins",
            CheckStatus::Fail,
            format!("Margin fetch failed: {e}"),
        ),
    };
    checks.push(margin_check);

    let any_fail = checks.iter().any(|c| c.status == CheckStatus::Fail);
    let any_warn = checks.iter().any(|c| c.status == CheckStatus::Warn);

    let verdict = if halt_automation {
        PreMarketVerdict::HaltAutomation
    } else if any_fail {
        PreMarketVerdict::Blocked
    } else if any_warn {
        PreMarketVerdict::ReadyWithWarnings
    } else {
        PreMarketVerdict::Ready
    };

    PreMarketReport {
        checked_utc: inputs.now_utc,
        mode: inputs.mode,
        verdict,
        halt_automation,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{BrokerAdapterKind, SegmentMargin};
    use chrono::Duration;
    use om_domain::Money;

    fn sample_config() -> OmConfig {
        let toml_str = include_str!("../../../config/defaults.toml");
        OmConfig::from_toml_str(toml_str).unwrap()
    }

    fn sample_margins(now: DateTime<Utc>) -> MarginsSnapshot {
        MarginsSnapshot {
            equity: SegmentMargin {
                enabled: true,
                available_cash: Money::from_str_exact("500000.00").unwrap(),
                collateral: Money::ZERO,
                used_margin: Money::from_str_exact("100000.00").unwrap(),
                net_available: Money::from_str_exact("400000.00").unwrap(),
            },
            commodity: SegmentMargin {
                enabled: false,
                available_cash: Money::ZERO,
                collateral: Money::ZERO,
                used_margin: Money::ZERO,
                net_available: Money::ZERO,
            },
            fetched_utc: now,
        }
    }

    #[test]
    fn paper_mode_passes_without_static_ip_while_live_blocks_mismatch_and_drift_halts_automation() {
        let cfg = sample_config();
        let now = DateTime::parse_from_rfc3339("2026-12-31T09:05:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let session = SessionInfo {
            account_id: "puneet-main".into(),
            mode: TradingMode::Paper,
            adapter: BrokerAdapterKind::KiteConnect,
            state: SessionState::SignedIn,
            login_utc: Some(now),
            expires_utc: Some(now + Duration::hours(21)),
            message: "Signed in as PV001".into(),
        };
        let margins = sample_margins(now);

        // 1) Paper mode with all healthy -> Ready (even with no static IP)
        let r1 = run_premarket_checks(&PreMarketInputs {
            now_utc: now,
            mode: TradingMode::Paper,
            config: &cfg,
            session: &session,
            observed_egress_ip: None,
            registered_static_ips: &[],
            reference_clock_utc: Some(now - Duration::milliseconds(120)),
            instrument_master_valid_date: Some(today),
            instrument_diff: None,
            feed_healthy: true,
            margins: Ok(&margins),
        });
        assert_eq!(r1.verdict, PreMarketVerdict::Ready);
        assert!(!r1.halt_automation);

        // 2) Live mode with unregistered IP -> Blocked
        let r2 = run_premarket_checks(&PreMarketInputs {
            now_utc: now,
            mode: TradingMode::Live,
            config: &cfg,
            session: &session,
            observed_egress_ip: Some("203.0.113.99"),
            registered_static_ips: &["198.51.100.10".into()],
            reference_clock_utc: Some(now),
            instrument_master_valid_date: Some(today),
            instrument_diff: None,
            feed_healthy: true,
            margins: Ok(&margins),
        });
        assert_eq!(r2.verdict, PreMarketVerdict::Blocked);
        assert_eq!(
            r2.checks
                .iter()
                .find(|c| c.id == "static_ip")
                .unwrap()
                .status,
            CheckStatus::Fail
        );

        // 3) Clock drift > 2000ms (NFR-8) -> HaltAutomation!
        let r3 = run_premarket_checks(&PreMarketInputs {
            now_utc: now,
            mode: TradingMode::Paper,
            config: &cfg,
            session: &session,
            observed_egress_ip: None,
            registered_static_ips: &[],
            reference_clock_utc: Some(now - Duration::milliseconds(2500)),
            instrument_master_valid_date: Some(today),
            instrument_diff: None,
            feed_healthy: true,
            margins: Ok(&margins),
        });
        assert_eq!(r3.verdict, PreMarketVerdict::HaltAutomation);
        assert!(r3.halt_automation);
    }
}
