//! Reusable contract test suite for any [`MarketHistoryStore`] implementation (`ADR-23`).
//!
//! Run `run_market_history_contract_suite` against BOTH `InMemoryMarketHistoryStore` (1D-1)
//! and `om-market-history-duckdb` (1D-3) to guarantee bit-for-bit identical semantics.

use crate::store::{
    ist_trading_date, normalize_utc_micros, CandleInterval, CandleQuery, CandleRecord,
    MarketHistoryError, MarketHistoryStore, TickQuery, TickRecord, TimeRange,
};
use chrono::{Duration, TimeZone, Utc};
use om_domain::{Exchange, Price};

fn price(s: &str) -> Price {
    Price::from_str_exact(s).expect("valid decimal price")
}

fn sample_tick(token: u64, ts: chrono::DateTime<Utc>, seq: u32, ltp: &str) -> TickRecord {
    TickRecord {
        instrument_token: token,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        exchange_timestamp_utc: Some(ts),
        received_utc: ts + Duration::milliseconds(5),
        sequence: seq,
        last_price: price(ltp),
        last_traded_qty: Some(10),
        volume_traded: Some(1_000),
        oi: None,
        best_bid: Some(price(ltp)),
        best_bid_qty: Some(100),
        best_ask: Some(price(ltp)),
        best_ask_qty: Some(100),
    }
}

fn sample_candle(
    token: u64,
    interval: CandleInterval,
    start: chrono::DateTime<Utc>,
    ohlc: (&str, &str, &str, &str),
    vol: u64,
    complete: bool,
    rev: u32,
) -> CandleRecord {
    let (o, h, l, c) = ohlc;
    CandleRecord {
        instrument_token: token,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        interval,
        interval_start_utc: start,
        open: price(o),
        high: price(h),
        low: price(l),
        close: price(c),
        volume: vol,
        oi: None,
        is_complete: complete,
        revision: rev,
    }
}

/// Runs the complete behavioral contract against a fresh store produced by `make_store`.
pub fn run_market_history_contract_suite<S, F>(mut make_store: F)
where
    S: MarketHistoryStore,
    F: FnMut() -> S,
{
    contract_ordering_dedup_late_ticks_and_microsecond_precision(&make_store());
    contract_candle_revisions_incomplete_filter_and_validation(&make_store());
    contract_retention_pruning_leaves_candles_intact(&make_store());
    contract_decimal_precision_cds_4dp_and_ist_session_dates(&make_store());
    contract_concurrent_reads_and_writes(&make_store());
}

pub fn contract_ordering_dedup_late_ticks_and_microsecond_precision(
    store: &dyn MarketHistoryStore,
) {
    let base = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap();
    // Sub-microsecond nanoseconds (e.g. 123_456_789 ns -> 123_456_000 ns) normalize identically.
    let t1_raw = base + Duration::nanoseconds(123_456_789);
    let t2 = base + Duration::seconds(2);
    let t0_late = base - Duration::seconds(1);

    let r1 = store
        .append_ticks(&[
            sample_tick(408065, t2, 0, "1502.00"),
            sample_tick(408065, t1_raw, 1, "1501.05"),
            sample_tick(408065, t1_raw, 0, "1501.00"),
        ])
        .unwrap();
    assert_eq!(r1.inserted, 3);
    assert_eq!(r1.deduplicated, 0);
    assert_eq!(r1.late_arrived, 2); // Both t1_raw ticks arrived after t2.

    // Duplicate + late-arriving tick
    let r2 = store
        .append_ticks(&[
            sample_tick(408065, t1_raw, 0, "1501.00"),
            sample_tick(408065, t0_late, 0, "1499.50"),
        ])
        .unwrap();
    assert_eq!(r2.inserted, 1);
    assert_eq!(r2.deduplicated, 1);
    assert_eq!(r2.late_arrived, 1);

    let rows = store
        .query_ticks(&TickQuery {
            instrument_token: 408065,
            range: TimeRange::new(base - Duration::seconds(5), base + Duration::seconds(5))
                .unwrap(),
            limit: None,
        })
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].last_price, price("1499.50"));
    assert_eq!(rows[1].last_price, price("1501.00"));
    assert_eq!(
        rows[1].effective_timestamp_utc(),
        normalize_utc_micros(t1_raw)
    );
    assert_eq!(rows[2].last_price, price("1501.05"));
    assert_eq!(rows[2].sequence, 1);
    assert_eq!(rows[3].last_price, price("1502.00"));

    // Limit respected
    let limited = store
        .query_ticks(&TickQuery {
            instrument_token: 408065,
            range: TimeRange::new(base - Duration::seconds(5), base + Duration::seconds(5))
                .unwrap(),
            limit: Some(2),
        })
        .unwrap();
    assert_eq!(limited.len(), 2);
}

pub fn contract_candle_revisions_incomplete_filter_and_validation(store: &dyn MarketHistoryStore) {
    let t0 = Utc.with_ymd_and_hms(2026, 7, 15, 3, 45, 0).unwrap();
    let t1 = t0 + Duration::minutes(1);

    // Invalid OHLC (high < low) fails closed without partial write
    let bad = sample_candle(
        408065,
        CandleInterval::Minute1,
        t0,
        ("100", "95", "105", "100"),
        10,
        true,
        0,
    );
    assert!(matches!(
        store.upsert_candles(&[bad]),
        Err(MarketHistoryError::InvalidRecord(_))
    ));

    // Insert in-progress bar then finalize at same revision
    let w1 = store
        .upsert_candles(&[
            sample_candle(
                408065,
                CandleInterval::Minute1,
                t0,
                ("1500", "1505", "1498", "1502"),
                500,
                false,
                0,
            ),
            sample_candle(
                408065,
                CandleInterval::Minute1,
                t1,
                ("1502", "1508", "1501", "1507"),
                300,
                false,
                0,
            ),
        ])
        .unwrap();
    assert_eq!(w1.inserted, 2);

    // Excluding incomplete bars returns empty
    let q_complete = CandleQuery {
        instrument_token: 408065,
        interval: CandleInterval::Minute1,
        range: TimeRange::new(t0, t1 + Duration::minutes(1)).unwrap(),
        include_incomplete: false,
        limit: None,
    };
    assert!(store.query_candles(&q_complete).unwrap().is_empty());

    // Finalize bar t0 at revision 0 -> updated
    let w2 = store
        .upsert_candles(&[sample_candle(
            408065,
            CandleInterval::Minute1,
            t0,
            ("1500", "1506", "1498", "1505"),
            700,
            true,
            0,
        )])
        .unwrap();
    assert_eq!(w2.updated, 1);

    // Re-writing same finalized bar at revision 0 with different close is ignored without revision bump
    let w3 = store
        .upsert_candles(&[sample_candle(
            408065,
            CandleInterval::Minute1,
            t0,
            ("1500", "1506", "1498", "1501"),
            700,
            true,
            0,
        )])
        .unwrap();
    assert_eq!(w3.ignored_stale, 1);

    // Historical correction at revision 1 updates cleanly; older revision 0 afterward is ignored_stale
    let w4 = store
        .upsert_candles(&[sample_candle(
            408065,
            CandleInterval::Minute1,
            t0,
            ("1500", "1509", "1498", "1508"),
            750,
            true,
            1,
        )])
        .unwrap();
    assert_eq!(w4.updated, 1);

    let w5 = store
        .upsert_candles(&[sample_candle(
            408065,
            CandleInterval::Minute1,
            t0,
            ("1500", "1506", "1498", "1505"),
            700,
            true,
            0,
        )])
        .unwrap();
    assert_eq!(w5.ignored_stale, 1);

    let rows = store.query_candles(&q_complete).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].close, price("1508"));
    assert_eq!(rows[0].revision, 1);
}

pub fn contract_retention_pruning_leaves_candles_intact(store: &dyn MarketHistoryStore) {
    let day1 = Utc.with_ymd_and_hms(2026, 6, 1, 4, 30, 0).unwrap();
    let day40 = day1 + Duration::days(39);
    let cutoff = day40 - Duration::days(30);

    store
        .append_ticks(&[
            sample_tick(408065, day1, 0, "1400.00"),
            sample_tick(408065, day40, 0, "1500.00"),
        ])
        .unwrap();
    store
        .upsert_candles(&[sample_candle(
            408065,
            CandleInterval::Day1,
            day1,
            ("1390", "1410", "1385", "1405"),
            10_000,
            true,
            0,
        )])
        .unwrap();

    let pruned = store.prune_ticks_before(cutoff).unwrap();
    assert_eq!(pruned.ticks_deleted, 1);

    let ticks = store
        .query_ticks(&TickQuery {
            instrument_token: 408065,
            range: TimeRange::new(day1 - Duration::hours(1), day40 + Duration::hours(1)).unwrap(),
            limit: None,
        })
        .unwrap();
    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].last_price, price("1500.00"));

    // Historical Day1 candle from day1 MUST remain intact!
    let candles = store
        .query_candles(&CandleQuery {
            instrument_token: 408065,
            interval: CandleInterval::Day1,
            range: TimeRange::new(day1 - Duration::hours(1), day40 + Duration::hours(1)).unwrap(),
            include_incomplete: true,
            limit: None,
        })
        .unwrap();
    assert_eq!(candles.len(), 1);
}

pub fn contract_decimal_precision_cds_4dp_and_ist_session_dates(store: &dyn MarketHistoryStore) {
    // 2026-07-15 19:00 UTC == 2026-07-16 00:30 IST!
    let utc = Utc.with_ymd_and_hms(2026, 7, 15, 19, 0, 0).unwrap();
    assert_eq!(ist_trading_date(utc).to_string(), "2026-07-16");

    let mut cds_tick = sample_tick(999001, utc, 0, "83.1225");
    cds_tick.exchange = Exchange::CDS;
    cds_tick.tradingsymbol = "usdinr26julfut".into(); // tests uppercase normalization
    store.append_ticks(&[cds_tick]).unwrap();

    let rows = store
        .query_ticks(&TickQuery {
            instrument_token: 999001,
            range: TimeRange::new(utc - Duration::seconds(1), utc + Duration::seconds(1)).unwrap(),
            limit: None,
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tradingsymbol, "USDINR26JULFUT");
    assert_eq!(rows[0].last_price, price("83.1225"));
}

pub fn contract_concurrent_reads_and_writes(store: &dyn MarketHistoryStore) {
    let base = Utc.with_ymd_and_hms(2026, 7, 15, 5, 0, 0).unwrap();
    std::thread::scope(|s| {
        let writer = s.spawn(|| {
            for i in 0..50i64 {
                store
                    .append_ticks(&[sample_tick(
                        777001,
                        base + Duration::milliseconds(i * 10),
                        0,
                        "2500.05",
                    )])
                    .unwrap();
            }
        });
        let reader = s.spawn(|| {
            for _ in 0..50 {
                let rows = store
                    .query_ticks(&TickQuery {
                        instrument_token: 777001,
                        range: TimeRange::new(base, base + Duration::seconds(10)).unwrap(),
                        limit: None,
                    })
                    .unwrap();
                // Always monotonically sorted even under concurrent writes
                for w in rows.windows(2) {
                    assert!(w[0].effective_timestamp_utc() <= w[1].effective_timestamp_utc());
                }
            }
        });
        writer.join().unwrap();
        reader.join().unwrap();
    });
    assert!(store.health().total_ticks >= 50);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::InMemoryMarketHistoryStore;
    use crate::store::{HistoryBackendKind, HistoryDurability};

    #[test]
    fn in_memory_store_passes_full_market_history_contract() {
        run_market_history_contract_suite(InMemoryMarketHistoryStore::new);
    }

    #[test]
    fn in_memory_store_reports_explicit_durability_and_injected_faults() {
        let store = InMemoryMarketHistoryStore::new();
        let h = store.health();
        assert_eq!(h.backend, HistoryBackendKind::InMemory);
        assert_eq!(h.durability, HistoryDurability::VolatileInMemory);
        assert!(h.healthy);

        store.set_fault(Some(MarketHistoryError::Unavailable("disk full".into())));
        assert!(!store.health().healthy);
        assert!(matches!(
            store.append_ticks(&[]),
            Err(MarketHistoryError::Unavailable(_))
        ));
        store.set_fault(None);
        assert!(store.health().healthy);
    }
}
