//! One-minute OHLCV bars built from live ticks.

use chrono::{DateTime, Duration, Timelike, Utc};
use om_broker::MarketTick;
use om_domain::{Exchange, Price};
use om_market_history::{normalize_utc_micros, CandleInterval, CandleRecord};
use std::collections::HashMap;

/// How long after a minute ends its last ticks may still arrive.
const CLOSE_GRACE_SECS: i64 = 5;

/// Builds bars per instrument. Marks a bar complete only if the feed was connected for the whole
/// minute, so a bar that starts or ends with a gap is never mistaken for a full one.
#[derive(Debug, Default)]
pub(super) struct CandleBuilder {
    series: HashMap<u64, Series>,
}

#[derive(Debug)]
struct Series {
    exchange: Exchange,
    tradingsymbol: String,
    /// Ticks have been received without a break since this time.
    connected_since: DateTime<Utc>,
    /// Exchange's cumulative day volume at the latest tick.
    day_volume: Option<u64>,
    open_bar: Option<Bar>,
    last_closed_start: Option<DateTime<Utc>>,
}

#[derive(Debug)]
struct Bar {
    start: DateTime<Utc>,
    open: Price,
    high: Price,
    low: Price,
    close: Price,
    volume: u64,
    oi: Option<u64>,
    interrupted: bool,
}

impl CandleBuilder {
    /// Adds a tick and returns the previous bar if this tick starts a new minute.
    pub(super) fn add(
        &mut self,
        exchange: Exchange,
        tradingsymbol: &str,
        tick: &MarketTick,
        at_utc: DateTime<Utc>,
    ) -> Option<CandleRecord> {
        let series = self
            .series
            .entry(tick.instrument_token)
            .or_insert_with(|| Series {
                exchange,
                tradingsymbol: tradingsymbol.to_string(),
                connected_since: at_utc,
                day_volume: None,
                open_bar: None,
                last_closed_start: None,
            });
        let start = minute_of(at_utc);
        let traded = series.traded_since_last_tick(tick.volume_traded);

        let too_late = series
            .last_closed_start
            .is_some_and(|closed| start <= closed)
            || series.open_bar.as_ref().is_some_and(|b| start < b.start);
        if too_late {
            return None;
        }
        let finished = match &series.open_bar {
            Some(bar) if bar.start < start => series.close_bar(tick.instrument_token),
            _ => None,
        };
        let price = tick.last_price;
        let bar = series.open_bar.get_or_insert(Bar {
            start,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 0,
            oi: None,
            interrupted: false,
        });
        if price.as_decimal() > bar.high.as_decimal() {
            bar.high = price;
        }
        if price.as_decimal() < bar.low.as_decimal() {
            bar.low = price;
        }
        bar.close = price;
        bar.volume = bar.volume.saturating_add(traded);
        bar.oi = tick.oi.or(bar.oi);
        finished
    }

    /// Closes bars whose minute is over, so the last bar of a quiet instrument is not lost.
    pub(super) fn close_finished(&mut self, now_utc: DateTime<Utc>) -> Vec<CandleRecord> {
        let cutoff = now_utc - Duration::minutes(1) - Duration::seconds(CLOSE_GRACE_SECS);
        self.close_where(|bar| bar.start <= cutoff)
    }

    /// Closes every bar. A bar cut off before its minute ended is marked incomplete.
    pub(super) fn close_all(&mut self, now_utc: DateTime<Utc>) -> Vec<CandleRecord> {
        for bar in self.series.values_mut().filter_map(|s| s.open_bar.as_mut()) {
            bar.interrupted |= now_utc < bar.start + Duration::minutes(1);
        }
        self.close_where(|_| true)
    }

    /// Records that ticks may have been missed up to `now_utc`.
    pub(super) fn mark_gap(&mut self, now_utc: DateTime<Utc>) {
        for series in self.series.values_mut() {
            series.connected_since = now_utc;
            // Volume traded during the gap belongs to no bar that can be named.
            series.day_volume = None;
            if let Some(bar) = &mut series.open_bar {
                bar.interrupted = true;
            }
        }
    }

    fn close_where(&mut self, due: impl Fn(&Bar) -> bool) -> Vec<CandleRecord> {
        self.series
            .iter_mut()
            .filter(|(_, s)| s.open_bar.as_ref().is_some_and(&due))
            .filter_map(|(&token, s)| s.close_bar(token))
            .collect()
    }
}

impl Series {
    fn traded_since_last_tick(&mut self, day_volume: Option<u64>) -> u64 {
        let Some(now) = day_volume else {
            return 0;
        };
        let traded = match self.day_volume {
            // A lower figure means the exchange started a new day.
            Some(before) if now < before => now,
            Some(before) => now - before,
            None => 0,
        };
        self.day_volume = Some(now);
        traded
    }

    fn close_bar(&mut self, instrument_token: u64) -> Option<CandleRecord> {
        let bar = self.open_bar.take()?;
        self.last_closed_start = Some(bar.start);
        Some(CandleRecord {
            instrument_token,
            exchange: self.exchange,
            tradingsymbol: self.tradingsymbol.clone(),
            interval: CandleInterval::Minute1,
            interval_start_utc: bar.start,
            open: bar.open,
            high: bar.high,
            low: bar.low,
            close: bar.close,
            volume: bar.volume,
            oi: bar.oi,
            is_complete: !bar.interrupted && self.connected_since <= bar.start,
            revision: 0,
        })
    }
}

fn minute_of(at_utc: DateTime<Utc>) -> DateTime<Utc> {
    at_utc
        .with_second(0)
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or_else(|| normalize_utc_micros(at_utc))
}
