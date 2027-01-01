//! Whether prices and the feed are recent enough to trade on.

use crate::market_hours::{market_hours_status_ist, MarketCalendar, MarketHoursStatus};
use chrono::{DateTime, Duration, Utc};
use om_domain::Exchange;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration as StdDuration, Instant};

/// Multi-tier market feed heartbeat health (`NFR-7`: early 5s warning + 15s unhealthy threshold).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedHealth {
    /// Feed activity received within the last 5 seconds (dual-clock verified).
    Healthy,
    /// Feed silent for > 5 seconds and <= 15 seconds — surface visible warning (`NFR-7`).
    DegradedWarning,
    /// Feed silent for > 15 seconds, never received activity, or clock anomaly.
    Unhealthy,
}

/// Explicit per-instrument tick freshness state (`MKT-5`, `RSK-10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TickFreshness {
    /// Live tick received within `stale_threshold` (monotonic / non-negative elapsed time).
    Fresh,
    /// Market is open, and last tick is older than `stale_threshold` (or clock rolled backwards).
    Stale,
    /// Market is open, and NO tick has ever arrived for this instrument (has no usable price!).
    NoTickReceived,
    /// Exchange is confirmed closed (outside market hours / holiday).
    MarketClosed,
    /// Exchange has an unconfirmed provisional special session today; fail closed for automation.
    UncertainMarketHours,
}

#[derive(Debug, Clone)]
struct TrackedToken {
    exchange: Exchange,
    last_tick_utc: Option<DateTime<Utc>>,
    last_tick_mono: Option<Instant>,
}

/// Tracks per-instrument tick freshness during market hours (`MKT-5`, `RSK-10`) and feed heartbeat health (`ACC-3`).
///
/// Production consumers (`om-core` / Phase 1D) MUST use the default dual-clock methods
/// (`freshness`, `is_stale`, `stale_tokens`, `is_feed_healthy`) paired with `record_tick_mono` /
/// `record_heartbeat_mono`: both monotonic `Instant` and wall-clock UTC must agree, preventing
/// stale ticks after macOS sleep OR backward clock adjustments while retaining UTC timestamps for
/// audit. Offline replay helpers are explicitly suffixed `*_utc_replay`.
pub struct StalenessTracker {
    stale_threshold: Duration,
    stale_threshold_std: StdDuration,
    feed_heartbeat_timeout: Duration,
    feed_heartbeat_timeout_std: StdDuration,
    last_feed_activity_utc: Option<DateTime<Utc>>,
    last_feed_activity_mono: Option<Instant>,
    calendar: MarketCalendar,
    tokens: HashMap<u64, TrackedToken>,
}

impl StalenessTracker {
    pub fn new(stale_price_threshold_secs: u64) -> Self {
        Self::with_calendar(stale_price_threshold_secs, MarketCalendar::default())
    }

    pub fn with_calendar(stale_price_threshold_secs: u64, calendar: MarketCalendar) -> Self {
        Self {
            stale_threshold: Duration::seconds(stale_price_threshold_secs as i64),
            stale_threshold_std: StdDuration::from_secs(stale_price_threshold_secs),
            feed_heartbeat_timeout: Duration::seconds(15),
            feed_heartbeat_timeout_std: StdDuration::from_secs(15),
            last_feed_activity_utc: None,
            last_feed_activity_mono: None,
            calendar,
            tokens: HashMap::new(),
        }
    }

    pub fn register_token(&mut self, token: u64, exchange: Exchange) {
        self.tokens.entry(token).or_insert(TrackedToken {
            exchange,
            last_tick_utc: None,
            last_tick_mono: None,
        });
    }

    /// Records a WebSocket heartbeat with both audit UTC timestamp and monotonic `Instant`.
    pub fn record_heartbeat_mono(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        self.last_feed_activity_utc = Some(now_utc);
        self.last_feed_activity_mono = Some(now_mono);
    }

    pub fn record_heartbeat(&mut self, now_utc: DateTime<Utc>) {
        self.record_heartbeat_mono(now_utc, Instant::now());
    }

    /// Records a live tick with both audit UTC timestamp and monotonic `Instant`.
    pub fn record_tick_mono(
        &mut self,
        token: u64,
        exchange: Exchange,
        received_utc: DateTime<Utc>,
        received_mono: Instant,
    ) {
        self.last_feed_activity_utc = Some(received_utc);
        self.last_feed_activity_mono = Some(received_mono);
        self.tokens
            .entry(token)
            .and_modify(|e| {
                e.last_tick_utc = Some(received_utc);
                e.last_tick_mono = Some(received_mono);
            })
            .or_insert(TrackedToken {
                exchange,
                last_tick_utc: Some(received_utc),
                last_tick_mono: Some(received_mono),
            });
    }

    pub fn record_tick(&mut self, token: u64, exchange: Exchange, received_utc: DateTime<Utc>) {
        self.record_tick_mono(token, exchange, received_utc, Instant::now());
    }

    /// Returns the last recorded UTC tick timestamp for audit & reporting.
    pub fn last_tick_utc(&self, token: u64) -> Option<DateTime<Utc>> {
        self.tokens.get(&token).and_then(|t| t.last_tick_utc)
    }

    /// Dual-clock heartbeat health check (**production default**):
    /// requires BOTH monotonic `Instant` AND wall-clock UTC elapsed durations to be within
    /// `0..=feed_heartbeat_timeout`. Immune to macOS sleep AND backward wall-clock rollbacks.
    pub fn is_feed_healthy(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        !matches!(self.feed_health(now_utc, now_mono), FeedHealth::Unhealthy)
    }

    /// Dual-clock tiered feed health (`NFR-7`): warns after `5s` silence (`DegradedWarning`) and
    /// marks `Unhealthy` after `15s` (or on missing activity / backward clock anomaly).
    pub fn feed_health(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> FeedHealth {
        let warn_std = StdDuration::from_secs(5);
        let warn_utc = Duration::seconds(5);
        let (Some(last_mono), Some(last_utc)) =
            (self.last_feed_activity_mono, self.last_feed_activity_utc)
        else {
            return FeedHealth::Unhealthy;
        };
        let Some(mono_elapsed) = now_mono.checked_duration_since(last_mono) else {
            return FeedHealth::Unhealthy;
        };
        let utc_elapsed = now_utc - last_utc;
        if utc_elapsed < Duration::zero()
            || mono_elapsed > self.feed_heartbeat_timeout_std
            || utc_elapsed > self.feed_heartbeat_timeout
        {
            return FeedHealth::Unhealthy;
        }
        if mono_elapsed > warn_std || utc_elapsed > warn_utc {
            FeedHealth::DegradedWarning
        } else {
            FeedHealth::Healthy
        }
    }

    /// Wall-clock-only heartbeat check strictly for deterministic offline replay/tests.
    /// Production consumers (`om-core` / Phase 1D) MUST call `is_feed_healthy(now_utc, now_mono)`.
    pub fn is_feed_healthy_utc_replay(&self, now_utc: DateTime<Utc>) -> bool {
        self.last_feed_activity_utc.is_some_and(|ts| {
            let elapsed = now_utc - ts;
            elapsed >= Duration::zero() && elapsed <= self.feed_heartbeat_timeout
        })
    }

    /// Dual-clock tick freshness check (**production default**):
    /// requires BOTH monotonic `Instant` AND wall-clock UTC elapsed durations to agree within
    /// `0..=stale_threshold`. Immune to macOS sleep (`Instant` pauses while UTC advances) AND
    /// backward system-clock steps.
    pub fn freshness(
        &self,
        token: u64,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> TickFreshness {
        let Some(entry) = self.tokens.get(&token) else {
            return TickFreshness::NoTickReceived;
        };
        match market_hours_status_ist(entry.exchange, now_utc, &self.calendar) {
            MarketHoursStatus::Closed => return TickFreshness::MarketClosed,
            MarketHoursStatus::UncertainProvisional { .. } => {
                return TickFreshness::UncertainMarketHours;
            }
            MarketHoursStatus::Open => {}
        }
        match (entry.last_tick_mono, entry.last_tick_utc) {
            (None, _) | (_, None) => TickFreshness::NoTickReceived,
            (Some(last_mono), Some(last_utc)) => {
                let mono_ok = now_mono
                    .checked_duration_since(last_mono)
                    .is_some_and(|elapsed| elapsed <= self.stale_threshold_std);
                let utc_elapsed = now_utc - last_utc;
                let utc_ok = utc_elapsed >= Duration::zero() && utc_elapsed <= self.stale_threshold;
                if mono_ok && utc_ok {
                    TickFreshness::Fresh
                } else {
                    TickFreshness::Stale
                }
            }
        }
    }

    /// Wall-clock-only tick freshness check strictly for deterministic offline replay/tests.
    /// Production consumers (`om-core` / Phase 1D) MUST call `freshness(token, now_utc, now_mono)`.
    pub fn freshness_utc_replay(&self, token: u64, now_utc: DateTime<Utc>) -> TickFreshness {
        let Some(entry) = self.tokens.get(&token) else {
            return TickFreshness::NoTickReceived;
        };
        match market_hours_status_ist(entry.exchange, now_utc, &self.calendar) {
            MarketHoursStatus::Closed => return TickFreshness::MarketClosed,
            MarketHoursStatus::UncertainProvisional { .. } => {
                return TickFreshness::UncertainMarketHours;
            }
            MarketHoursStatus::Open => {}
        }
        match entry.last_tick_utc {
            None => TickFreshness::NoTickReceived,
            Some(last) => {
                let elapsed = now_utc - last;
                if elapsed < Duration::zero() || elapsed > self.stale_threshold {
                    TickFreshness::Stale
                } else {
                    TickFreshness::Fresh
                }
            }
        }
    }

    /// Dual-clock stale check (**production default**): blocks automation on `Stale`,
    /// `NoTickReceived`, or `UncertainMarketHours`.
    pub fn is_stale(&self, token: u64, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        matches!(
            self.freshness(token, now_utc, now_mono),
            TickFreshness::Stale
                | TickFreshness::NoTickReceived
                | TickFreshness::UncertainMarketHours
        )
    }

    /// Wall-clock-only stale check strictly for deterministic offline replay/tests.
    pub fn is_stale_utc_replay(&self, token: u64, now_utc: DateTime<Utc>) -> bool {
        matches!(
            self.freshness_utc_replay(token, now_utc),
            TickFreshness::Stale
                | TickFreshness::NoTickReceived
                | TickFreshness::UncertainMarketHours
        )
    }

    /// Dual-clock list of all stale/untrustworthy tokens (**production default**).
    pub fn stale_tokens(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> Vec<u64> {
        let mut stale: Vec<u64> = self
            .tokens
            .keys()
            .copied()
            .filter(|&tok| self.is_stale(tok, now_utc, now_mono))
            .collect();
        stale.sort_unstable();
        stale
    }

    /// Wall-clock-only stale token list strictly for deterministic offline replay/tests.
    pub fn stale_tokens_utc_replay(&self, now_utc: DateTime<Utc>) -> Vec<u64> {
        let mut stale: Vec<u64> = self
            .tokens
            .keys()
            .copied()
            .filter(|&tok| self.is_stale_utc_replay(tok, now_utc))
            .collect();
        stale.sort_unstable();
        stale
    }
}
