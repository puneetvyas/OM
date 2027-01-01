use crate::adapter::{BrokerError, MarginsSnapshot, SessionInfo, SessionState};
use crate::instruments::InstrumentMasterDiff;
use crate::market_hours::MarketCalendar;
use crate::session::ist_offset;
use crate::sntp::{SntpMeasurement, MAX_SNTP_ROUND_TRIP_DELAY_MS};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use om_domain::{Money, OmConfig, TradingMode};
use serde::{Deserialize, Serialize};

/// Maximum age of a `MarginsSnapshot` accepted as fresh during pre-market checks.
pub const MAX_MARGIN_SNAPSHOT_AGE_SECS: i64 = 300;
/// Maximum age of an `SntpMeasurement` accepted as fresh during pre-market checks.
pub const MAX_CLOCK_MEASUREMENT_AGE_SECS: i64 = 300;
/// Days ahead of an unconfirmed special session (e.g. Muhurat Trading) to start warning.
pub const UNCONFIRMED_SESSION_WARN_HORIZON_DAYS: i64 = 14;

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
    /// One or more required checks failed (session expired/mismatched, IP mismatch in Live, stale instruments/margins, feed down).
    Blocked,
    /// Clock drift exceeded `clock_halt_automation_drift_ms` or clock unverifiable in Live mode (`NFR-8`): automation MUST remain halted!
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
    /// Measured RFC 4330 SNTP offset & RTT for `NFR-8` drift check.
    /// Using `offset_ms` directly ensures elapsed time between measurement and check never counts as drift.
    pub clock_measurement: Option<SntpMeasurement>,
    /// Latest `valid_date` persisted in SQLite `instruments` table (`MKT-1`).
    pub instrument_master_valid_date: Option<NaiveDate>,
    /// Optional diff from today's instrument master refresh (`MKT-1`).
    pub instrument_diff: Option<&'a InstrumentMasterDiff>,
    /// Conflicting duplicate instrument tokens quarantined during refresh.
    pub instrument_conflicting_duplicates: &'a [u64],
    /// Loaded exchange holiday & special-session calendar (warn if current year has no entries).
    pub calendar: Option<&'a MarketCalendar>,
    /// Whether the WebSocket feed has received a recent heartbeat or tick (`MKT-5`).
    pub feed_healthy: bool,
    /// Outcome of live margin fetch (`ACC-3`, `POS-6`).
    pub margins: Result<&'a MarginsSnapshot, &'a BrokerError>,
}

/// Evaluates all `ACC-3` pre-market readiness checks deterministically.
pub fn run_premarket_checks(inputs: &PreMarketInputs<'_>) -> PreMarketReport {
    let mut halt_automation = false;
    let checks = vec![
        check_session(inputs),
        check_static_ip(inputs),
        check_clock(inputs, &mut halt_automation),
        check_instruments(inputs),
        check_feed(inputs),
        check_margins(inputs),
        check_calendar(inputs, &mut halt_automation),
    ];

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

/// Session validity + mode consistency (ACC-2, ACC-6)
fn check_session(inputs: &PreMarketInputs<'_>) -> PreMarketCheckItem {
    if inputs.session.mode != inputs.mode {
        PreMarketCheckItem::new(
            "session",
            "Zerodha Session",
            CheckStatus::Fail,
            format!(
                "Session mode mismatch: session is {:?} while {:?} pre-market check was requested",
                inputs.session.mode, inputs.mode
            ),
        )
    } else {
        match inputs.session.state {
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
        }
    }
}

/// Registered static IP check (ACC-3, OD-1: required for Live, informational for Paper)
fn check_static_ip(inputs: &PreMarketInputs<'_>) -> PreMarketCheckItem {
    match inputs.mode {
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
    }
}

/// NTP / Reference clock drift using measured SNTP offset, freshness & RTT guard (NFR-8)
fn check_clock(inputs: &PreMarketInputs<'_>, halt_automation: &mut bool) -> PreMarketCheckItem {
    match inputs.clock_measurement {
        None => {
            if inputs.mode == TradingMode::Live {
                *halt_automation = true;
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Fail,
                    "Reference NTP clock unreachable in Live mode — automation HALTED (NFR-8)",
                )
            } else {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Warn,
                    "Reference NTP clock unreachable in Paper mode; unable to verify drift",
                )
            }
        }
        Some(meas)
            if (inputs.now_utc - meas.measured_utc)
                > Duration::seconds(MAX_CLOCK_MEASUREMENT_AGE_SECS)
                || (inputs.now_utc - meas.measured_utc) < Duration::seconds(-60) =>
        {
            let age_secs = (inputs.now_utc - meas.measured_utc).num_seconds();
            if inputs.mode == TradingMode::Live {
                *halt_automation = true;
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Fail,
                    format!(
                        "SNTP clock measurement is stale (measured_utc={}, age={}s > {}s) in Live mode — automation HALTED (NFR-8)",
                        meas.measured_utc.to_rfc3339(),
                        age_secs,
                        MAX_CLOCK_MEASUREMENT_AGE_SECS
                    ),
                )
            } else {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Warn,
                    format!(
                        "SNTP clock measurement is stale (measured_utc={}, age={}s > {}s); re-query NTP",
                        meas.measured_utc.to_rfc3339(),
                        age_secs,
                        MAX_CLOCK_MEASUREMENT_AGE_SECS
                    ),
                )
            }
        }
        Some(meas) if meas.round_trip_delay_ms > MAX_SNTP_ROUND_TRIP_DELAY_MS => {
            if inputs.mode == TradingMode::Live {
                *halt_automation = true;
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Fail,
                    format!(
                        "SNTP round-trip delay {}ms exceeds {}ms reliability limit in Live mode — automation HALTED (NFR-8)",
                        meas.round_trip_delay_ms, MAX_SNTP_ROUND_TRIP_DELAY_MS
                    ),
                )
            } else {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Warn,
                    format!(
                        "SNTP round-trip delay {}ms exceeds {}ms reliability limit; clock measurement unreliable",
                        meas.round_trip_delay_ms, MAX_SNTP_ROUND_TRIP_DELAY_MS
                    ),
                )
            }
        }
        Some(meas) => {
            let drift_ms = meas.offset_ms.unsigned_abs();
            let warn_ms = inputs.config.operations.clock_warn_drift_ms;
            let halt_ms = inputs.config.operations.clock_halt_automation_drift_ms;
            if drift_ms > halt_ms {
                *halt_automation = true;
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Fail,
                    format!(
                        "Clock offset {}ms (|drift|={drift_ms}ms, rtt={}ms) exceeds {halt_ms}ms limit — automation HALTED (NFR-8)",
                        meas.offset_ms, meas.round_trip_delay_ms
                    ),
                )
            } else if drift_ms >= warn_ms {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Warn,
                    format!(
                        "Clock offset {}ms (|drift|={drift_ms}ms, rtt={}ms) exceeds {warn_ms}ms warning threshold",
                        meas.offset_ms, meas.round_trip_delay_ms
                    ),
                )
            } else {
                PreMarketCheckItem::new(
                    "clock_drift",
                    "System Clock Drift",
                    CheckStatus::Pass,
                    format!(
                        "Clock offset {}ms (rtt={}ms) within {warn_ms}ms threshold",
                        meas.offset_ms, meas.round_trip_delay_ms
                    ),
                )
            }
        }
    }
}

/// Instrument master freshness, daily diffs, and quarantined conflicting duplicates (MKT-1)
fn check_instruments(inputs: &PreMarketInputs<'_>) -> PreMarketCheckItem {
    let today_ist = inputs.now_utc.with_timezone(&ist_offset()).date_naive();
    match inputs.instrument_master_valid_date {
        Some(valid_date) if valid_date == today_ist => {
            let conflict_cnt = inputs.instrument_conflicting_duplicates.len();
            let diff_changed = inputs.instrument_diff.map_or(0, |d| d.changed.len());
            if conflict_cnt > 0 || diff_changed > 0 {
                let mut parts = Vec::new();
                if conflict_cnt > 0 {
                    parts.push(format!(
                        "{conflict_cnt} conflicting duplicate token(s) quarantined & blocked from trading ({:?})",
                        inputs.instrument_conflicting_duplicates
                    ));
                }
                if let Some(diff) = inputs.instrument_diff.filter(|d| !d.changed.is_empty()) {
                    parts.push(format!(
                        "{} lot/tick/expiry changes flagged today ({} added, {} removed)",
                        diff.changed.len(),
                        diff.added_tokens.len(),
                        diff.removed_tokens.len()
                    ));
                }
                PreMarketCheckItem::new(
                    "instruments",
                    "Instrument Master",
                    CheckStatus::Warn,
                    format!("Fresh for {today_ist}; {}", parts.join("; ")),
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
    }
}

/// Market data feed connectivity (MKT-5)
fn check_feed(inputs: &PreMarketInputs<'_>) -> PreMarketCheckItem {
    if inputs.feed_healthy {
        PreMarketCheckItem::new(
            "market_feed",
            "Market Data Feed",
            CheckStatus::Pass,
            "Market data is arriving",
        )
    } else {
        PreMarketCheckItem::new(
            "market_feed",
            "Market Data Feed",
            CheckStatus::Fail,
            "WebSocket market data feed disconnected or heartbeat timed out",
        )
    }
}

/// Margin fetch + freshness + non-zero Live check (ACC-3, POS-6)
fn check_margins(inputs: &PreMarketInputs<'_>) -> PreMarketCheckItem {
    match inputs.margins {
        Ok(m) => {
            let age = inputs.now_utc - m.fetched_utc;
            if age > Duration::seconds(MAX_MARGIN_SNAPSHOT_AGE_SECS) || age < Duration::seconds(-60)
            {
                PreMarketCheckItem::new(
                    "margins",
                    "Available Margins",
                    CheckStatus::Fail,
                    format!(
                        "Margin snapshot is stale (fetched_utc={}, age={}s > {}s)",
                        m.fetched_utc.to_rfc3339(),
                        age.num_seconds(),
                        MAX_MARGIN_SNAPSHOT_AGE_SECS
                    ),
                )
            } else if inputs.mode == TradingMode::Live
                && (!m.equity.enabled
                    || (m.equity.available_cash <= Money::ZERO
                        && m.equity.net_available <= Money::ZERO))
            {
                PreMarketCheckItem::new(
                    "margins",
                    "Available Margins",
                    CheckStatus::Fail,
                    format!(
                        "Live equity margins disabled or zero (enabled={}, cash={}, net={})",
                        m.equity.enabled, m.equity.available_cash, m.equity.net_available
                    ),
                )
            } else {
                PreMarketCheckItem::new(
                    "margins",
                    "Available Margins",
                    CheckStatus::Pass,
                    format!(
                        "Equity cash={}, net={}, utilised={:.1}%",
                        m.equity.available_cash,
                        m.equity.net_available,
                        m.equity.utilisation_pct()
                    ),
                )
            }
        }
        Err(e) => PreMarketCheckItem::new(
            "margins",
            "Available Margins",
            CheckStatus::Fail,
            format!("Margin fetch failed: {e}"),
        ),
    }
}

/// Exchange holiday & special-session calendar presence, year coverage & unconfirmed Muhurat warning
fn check_calendar(inputs: &PreMarketInputs<'_>, halt_automation: &mut bool) -> PreMarketCheckItem {
    let today_ist = inputs.now_utc.with_timezone(&ist_offset()).date_naive();
    match inputs.calendar {
        None => PreMarketCheckItem::new(
            "holiday_calendar",
            "Exchange Holiday Calendar",
            CheckStatus::Warn,
            "No exchange holiday calendar loaded; load config/holidays.toml so stale-price checks respect holidays and special sessions",
        ),
        Some(cal) => {
            let year = today_ist.year();
            if !cal.has_coverage_for_year(year) {
                PreMarketCheckItem::new(
                    "holiday_calendar",
                    "Exchange Holiday Calendar",
                    CheckStatus::Warn,
                    format!(
                        "Holiday calendar has no entries for {year}; refresh config/holidays.toml from NSE/BSE/MCX circulars"
                    ),
                )
            } else {
                let upcoming = cal.upcoming_unconfirmed_sessions(
                    today_ist,
                    UNCONFIRMED_SESSION_WARN_HORIZON_DAYS,
                );
                let provisional_exchanges = cal.provisional_exchanges_for_year(year);
                let has_unconfirmed_today = upcoming.iter().any(|(_, d)| *d == today_ist);
                if has_unconfirmed_today {
                    if inputs.mode == TradingMode::Live {
                        *halt_automation = true;
                        PreMarketCheckItem::new(
                            "holiday_calendar",
                            "Exchange Holiday Calendar",
                            CheckStatus::Fail,
                            format!(
                                "Today ({today_ist}) has an unconfirmed provisional special session — automation HALTED until official exchange circular timings are confirmed"
                            ),
                        )
                    } else {
                        PreMarketCheckItem::new(
                            "holiday_calendar",
                            "Exchange Holiday Calendar",
                            CheckStatus::Warn,
                            format!(
                                "Today ({today_ist}) has an unconfirmed provisional special session — confirm official exchange circular timings"
                            ),
                        )
                    }
                } else if !upcoming.is_empty() || !provisional_exchanges.is_empty() {
                    let mut notes = Vec::new();
                    if !provisional_exchanges.is_empty() {
                        let ex_list: Vec<String> = provisional_exchanges
                            .iter()
                            .map(ToString::to_string)
                            .collect();
                        notes.push(format!(
                            "provisional {year} calendar entries for [{}] pending official circular verification",
                            ex_list.join(", ")
                        ));
                    }
                    if !upcoming.is_empty() {
                        let mut dates: Vec<NaiveDate> = upcoming.iter().map(|(_, d)| *d).collect();
                        dates.dedup();
                        let date_list: Vec<String> =
                            dates.iter().map(|d| d.format("%Y-%m-%d").to_string()).collect();
                        notes.push(format!(
                            "upcoming special session(s) on {} have unconfirmed timings",
                            date_list.join(", ")
                        ));
                    }
                    PreMarketCheckItem::new(
                        "holiday_calendar",
                        "Exchange Holiday Calendar",
                        CheckStatus::Warn,
                        format!(
                            "Calendar loaded for {year}, with warnings: {} — verify official exchange circulars before Live trading",
                            notes.join("; ")
                        ),
                    )
                } else {
                    PreMarketCheckItem::new(
                        "holiday_calendar",
                        "Exchange Holiday Calendar",
                        CheckStatus::Pass,
                        format!("Holiday & special-session calendar loaded for {year}"),
                    )
                }
            }
        }
    }
}
