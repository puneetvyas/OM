//! Contract, durability, and partitioned ZSTD Parquet export tests for `om-market-history-duckdb`.

use chrono::{Duration, TimeZone, Utc};
use duckdb::Connection;
use om_domain::{Exchange, Price};
use om_market_history::contract_tests::run_market_history_contract_suite;
use om_market_history::{
    HistoryBackendKind, HistoryDurability, MarketHistoryStore, TickQuery, TickRecord, TimeRange,
};
use om_market_history_duckdb::DuckDbMarketHistoryStore;
use std::path::PathBuf;
use uuid::Uuid;

fn temp_history_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("om-duckdb-{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

#[test]
fn duckdb_adapter_passes_full_shared_market_history_contract_suite() {
    let root = temp_history_dir("contract");
    run_market_history_contract_suite(|| {
        let sub = root.join(Uuid::new_v4().to_string());
        DuckDbMarketHistoryStore::open(&sub).expect("open duckdb history store")
    });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn duckdb_adapter_persists_across_reopen_and_exports_atomic_partitioned_parquet() {
    let dir = temp_history_dir("reopen-parquet");
    let ts = Utc.with_ymd_and_hms(2026, 7, 15, 4, 30, 0).unwrap() + Duration::microseconds(123_456);

    {
        let store = DuckDbMarketHistoryStore::open(&dir).expect("open store");
        let health = store.health();
        assert_eq!(health.backend, HistoryBackendKind::DuckDbParquet);
        assert_eq!(health.durability, HistoryDurability::DurableOnDisk);
        assert!(health.healthy);

        let tick = TickRecord {
            instrument_token: 408065,
            exchange: Exchange::CDS,
            tradingsymbol: "USDINR26JULFUT".into(),
            exchange_timestamp_utc: Some(ts),
            received_utc: ts + Duration::milliseconds(2),
            sequence: 0,
            last_price: Price::from_str_exact("83.1225").unwrap(),
            last_traded_qty: Some(10),
            volume_traded: Some(5_000),
            oi: Some(25_000),
            best_bid: Some(Price::from_str_exact("83.1200").unwrap()),
            best_bid_qty: Some(50),
            best_ask: Some(Price::from_str_exact("83.1250").unwrap()),
            best_ask_qty: Some(40),
        };
        let res = store.append_ticks(&[tick]).expect("append tick");
        assert_eq!(res.inserted, 1);

        let export = store.export_ticks_parquet().expect("export parquet");
        assert_eq!(export.total_rows_exported, 1);
        assert_eq!(export.partitions_written.len(), 1);
        let pq_path = &export.partitions_written[0];
        assert!(pq_path.ends_with("exchange=CDS/date=2026-07-15/ticks.parquet"));
        assert!(pq_path.exists());

        // Verify the exported ZSTD Parquet file directly with DuckDB read_parquet.
        let verify_conn = Connection::open_in_memory().unwrap();
        let pq_escaped = pq_path.to_string_lossy().replace('\'', "''");
        let (sym, px): (String, String) = verify_conn
            .query_row(
                &format!(
                    "SELECT tradingsymbol, CAST(last_price AS VARCHAR) FROM read_parquet('{pq_escaped}')"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read_parquet");
        assert_eq!(sym, "USDINR26JULFUT");
        assert_eq!(px, "83.1225");

        store.flush().expect("checkpoint flush");
    }

    // Reopen after clean drop and confirm exact DECIMAL(18, 4) & UTC microsecond durability.
    let reopened = DuckDbMarketHistoryStore::open(&dir).expect("reopen store");
    let rows = reopened
        .query_ticks(&TickQuery {
            instrument_token: 408065,
            range: TimeRange::new(ts - Duration::seconds(1), ts + Duration::seconds(1)).unwrap(),
            limit: None,
        })
        .expect("query after reopen");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].last_price,
        Price::from_str_exact("83.1225").unwrap()
    );
    assert_eq!(rows[0].effective_timestamp_utc(), ts);

    let _ = std::fs::remove_dir_all(&dir);
}
