//! Phase 1F 10-day clock-advancing simulated paper soak and sustained `NFR-3` 3,000-instrument
//! verification.

#[allow(dead_code)]
mod support;

use chrono::{Duration, NaiveTime, TimeZone, Utc};
use om_broker::{
    ist_offset, BrokerAdapter, MarketCalendar, MarketTick, SubscriptionPriority, TickMode,
};
use om_core::{
    spawn_account_actor, AccountActorConfig, DemoDeviceAuthenticator, MarketHub,
    OffPathHistorySink, WallClock,
};
use om_domain::{
    Exchange, Instrument, Money, OmConfig, OrderRole, OrderType, Price, Product, Side, Validity,
};
use om_ipc::{IpcCommand, PlaceOrderParams};
use om_market_history::{
    CandleQuery, CandleRecord, CandleWriteResult, HistoryBackendKind, HistoryDurability,
    MarketHistoryError, MarketHistoryHealth, MarketHistoryStore, PruneResult, TickQuery,
    TickRecord, TickWriteResult,
};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use support::{instrument, open_test_calendar, price, tick, ACCOUNT, PAPER};
use uuid::Uuid;

fn default_config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap()
}

/// Builds a test calendar open across `days` consecutive IST dates starting at `start_utc`.
fn open_multi_day_calendar(start_utc: chrono::DateTime<Utc>, days: usize) -> MarketCalendar {
    let mut cal = MarketCalendar::default();
    let start_date = start_utc.with_timezone(&ist_offset()).date_naive();
    let last = NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
    for date in start_date.iter_days().take(days) {
        for exchange in [Exchange::NSE, Exchange::MCX] {
            cal.holidays.remove(&(exchange, date));
            cal.add_special_session(exchange, date, NaiveTime::MIN, last);
        }
    }
    cal
}

/// Simulates 10 distinct IST trading days of paper trading with an injectable advancing wall clock
/// across daemon restarts, overnight resting Day order expirations, multi-day CNC positions,
/// intraday round-trips, limit order cancellations, Paper Engine delta-journal compaction, and
/// daily reconciliations (`C1-14`, `X1-22`).
///
/// Verifies the R1 exit criterion: 0 unexplained account differences and 0 audit-chain errors.
#[tokio::test]
async fn ten_day_paper_soak_has_zero_unexplained_differences_and_intact_audit_chain() {
    let dir = std::env::temp_dir().join(format!("om-soak-10d-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let paper_path = dir.join("paper.json");
    let key = SecretString::new("soak-10d-hmac-key");

    let symbols = [
        ("INFY", 408065u64, "1500.00"),
        ("TCS", 2953217u64, "3800.00"),
        ("HDFCBANK", 341249u64, "1650.00"),
    ];
    // Anchor Day 1 at 10:00 IST (04:30 UTC) on a fixed date and advance +1 day per session.
    let day1_utc = Utc.with_ymd_and_hms(2026, 7, 1, 4, 30, 0).unwrap();
    let cal = open_multi_day_calendar(day1_utc, 15);
    let clock_slot = Arc::new(Mutex::new(day1_utc));
    let wall_clock: WallClock = {
        let slot = Arc::clone(&clock_slot);
        Arc::new(move || *slot.lock().unwrap())
    };

    // Initialize account once on Day 1.
    {
        let mut led = Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        led.upsert_account(&AccountRecord {
            account_id: ACCOUNT.into(),
            label: "10-Day Soak".into(),
            color_hex: "#2563EB".into(),
            mode_default: PAPER,
            bod_capital: Money::from_str_exact("2000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: day1_utc,
        })
        .unwrap();
    }

    let mut distinct_dates = std::collections::BTreeSet::new();
    let mut previous_day_resting_id: Option<Uuid> = None;

    for day in 0..10i64 {
        let day_now = day1_utc + Duration::days(day);
        *clock_slot.lock().unwrap() = day_now;
        let day_ist_date = day_now.with_timezone(&ist_offset()).date_naive();
        distinct_dates.insert(day_ist_date);

        let led = Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        let hub = Arc::new(MarketHub::new(5, cal.clone(), None));
        let insts: Vec<Instrument> = symbols
            .iter()
            .map(|(s, tok, _)| {
                let mut i = instrument(Exchange::NSE, s, *tok);
                i.valid_date = day_ist_date;
                i
            })
            .collect();
        hub.load_instruments(insts, Some(day_ist_date));

        let paper = Arc::new(
            PaperBrokerAdapter::with_calendar(
                PaperEngineConfig::with_capital(
                    ACCOUNT,
                    Money::from_str_exact("2000000.00").unwrap(),
                ),
                cal.clone(),
                day_now,
            )
            .with_auto_save_path(&paper_path)
            .unwrap(),
        );
        // Advance Paper Engine clock into today's session -> yesterday's resting Day order expires!
        let _ = paper.advance_time(day_now);
        for (sym, tok, px) in symbols {
            paper.register_instrument(Exchange::NSE, sym, tok, false, Decimal::new(5, 2));
            let t = tick(tok, px, day_now);
            paper.on_market_tick(Exchange::NSE, sym, t.clone());
            hub.ingest_tick(t, Instant::now());
        }

        let mut soak_cfg = default_config();
        soak_cfg.risk.internal_max_orders_per_sec = 10;
        let (guard, boot_report) = spawn_account_actor(
            AccountActorConfig {
                calendar: cal.clone(),
                wall_clock: Some(Arc::clone(&wall_clock)),
                device_authenticator: Arc::new(DemoDeviceAuthenticator),
                ..AccountActorConfig::paper_default(ACCOUNT, soak_cfg)
            },
            led,
            Arc::clone(&paper) as Arc<dyn BrokerAdapter>,
            Arc::clone(&hub),
            None,
        )
        .unwrap();
        assert!(
            boot_report.position_mismatches.is_empty(),
            "day {} startup had unexpected mismatches: {:?}",
            day + 1,
            boot_report.position_mismatches
        );
        assert!(
            boot_report.fill_shortfalls.is_empty(),
            "day {} startup had fill shortfalls: {:?}",
            day + 1,
            boot_report.fill_shortfalls
        );
        assert!(
            boot_report.unverified_prior_day_orders.is_empty(),
            "Paper broker reports final expired status; unexpected unverified orders on day {}: {:?}",
            day + 1,
            boot_report.unverified_prior_day_orders
        );

        let acct = guard.handle();

        // Day 2..10 boot >1800s after the prior trading day -> SEC-2 auto-locks overnight;
        // operator performs morning device-authenticated unlock before trading!
        if day > 0 {
            let unlocked = acct
                .execute(
                    format!("d{day}-unlock"),
                    IpcCommand::RiskUnlock {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        confirm: true,
                        note: format!("morning desk unlock day {}", day + 1),
                    },
                )
                .await;
            assert!(unlocked.ok, "day {} unlock failed: {unlocked:?}", day + 1);
        }

        // Verify yesterday's resting Day limit order reconciled cleanly to terminal `NotFilled`.
        if let Some(prev_id) = previous_day_resting_id.take() {
            let show = acct
                .execute(
                    format!("d{day}-prev"),
                    IpcCommand::OrderShow {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        internal_id: prev_id,
                    },
                )
                .await;
            assert!(show.ok);
            assert_eq!(
                show.data.unwrap()["order"]["state"],
                "NotFilled",
                "prior day's resting Day order should have expired cleanly across midnight on day {}",
                day + 1
            );
        }

        // Day 1: buy 2 CNC INFY to hold across the 10-day soak; Day 10: close them cleanly.
        if day == 0 {
            let cnc_buy = acct
                .execute(
                    "d0-cnc-buy".into(),
                    IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        exchange: Exchange::NSE,
                        tradingsymbol: "INFY".into(),
                        side: Side::Buy,
                        product: Product::CNC,
                        order_type: OrderType::Limit,
                        validity: Validity::Day,
                        quantity: 2,
                        price: Some(price("1500.00")),
                        trigger_price: None,
                        planned_stop_price: None,
                        market_protection: None,
                        role: OrderRole::Entry,
                        request_id: Some("soak-cnc-buy".into()),
                        confirm: true,
                        confirm_warnings: true,
                        override_note: Some("multi-day CNC carry".into()),
                    })),
                )
                .await;
            assert!(cnc_buy.ok, "CNC buy failed: {cnc_buy:?}");
        }

        // Intraday MIS round-trips across all 3 symbols (6 orders/day).
        for (idx, (sym, _, px)) in symbols.iter().enumerate() {
            let buy = acct
                .execute(
                    format!("d{day}-b-{idx}"),
                    IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        exchange: Exchange::NSE,
                        tradingsymbol: (*sym).into(),
                        side: Side::Buy,
                        product: Product::MIS,
                        order_type: OrderType::Limit,
                        validity: Validity::Day,
                        quantity: 5,
                        price: Some(price(px)),
                        trigger_price: None,
                        planned_stop_price: None,
                        market_protection: None,
                        role: OrderRole::Entry,
                        request_id: Some(format!("soak-d{day}-b-{idx}")),
                        confirm: true,
                        confirm_warnings: true,
                        override_note: Some("soak".into()),
                    })),
                )
                .await;
            assert!(buy.ok, "day {} buy {sym} failed: {buy:?}", day + 1);

            let sell = acct
                .execute(
                    format!("d{day}-s-{idx}"),
                    IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        exchange: Exchange::NSE,
                        tradingsymbol: (*sym).into(),
                        side: Side::Sell,
                        product: Product::MIS,
                        order_type: OrderType::Limit,
                        validity: Validity::Day,
                        quantity: 5,
                        price: Some(price(px)),
                        trigger_price: None,
                        planned_stop_price: None,
                        market_protection: None,
                        role: OrderRole::ExitOrStop,
                        request_id: Some(format!("soak-d{day}-s-{idx}")),
                        confirm: true,
                        confirm_warnings: true,
                        override_note: Some("soak".into()),
                    })),
                )
                .await;
            assert!(sell.ok, "day {} sell {sym} failed: {sell:?}", day + 1);
        }

        // Place and cancel one resting limit order intraday.
        let to_cancel = acct
            .execute(
                format!("d{day}-cplace"),
                IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    exchange: Exchange::NSE,
                    tradingsymbol: "INFY".into(),
                    side: Side::Buy,
                    product: Product::MIS,
                    order_type: OrderType::Limit,
                    validity: Validity::Day,
                    quantity: 1,
                    price: Some(price("1350.00")),
                    trigger_price: None,
                    planned_stop_price: None,
                    market_protection: None,
                    role: OrderRole::Entry,
                    request_id: Some(format!("soak-d{day}-cancel")),
                    confirm: true,
                    confirm_warnings: true,
                    override_note: Some("soak cancel".into()),
                })),
            )
            .await;
        assert!(to_cancel.ok);
        let cancel_id: Uuid = to_cancel.data.unwrap()["internal_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let cancelled = acct
            .execute(
                format!("d{day}-cancel"),
                IpcCommand::OrderCancel {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    internal_id: cancel_id,
                    reason: "intraday cancel".into(),
                    confirm: true,
                },
            )
            .await;
        assert!(cancelled.ok, "day {} cancel failed: {cancelled:?}", day + 1);

        // Leave one resting Day order open across midnight to exercise real EOD expiry on day+1.
        if day < 9 {
            let resting = acct
                .execute(
                    format!("d{day}-rest"),
                    IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        exchange: Exchange::NSE,
                        tradingsymbol: "INFY".into(),
                        side: Side::Buy,
                        product: Product::MIS,
                        order_type: OrderType::Limit,
                        validity: Validity::Day,
                        quantity: 1,
                        price: Some(price("1300.00")),
                        trigger_price: None,
                        planned_stop_price: None,
                        market_protection: None,
                        role: OrderRole::Entry,
                        request_id: Some(format!("soak-d{day}-rest")),
                        confirm: true,
                        confirm_warnings: true,
                        override_note: Some("overnight expiry test".into()),
                    })),
                )
                .await;
            assert!(resting.ok);
            let rdata = resting.data.unwrap();
            assert_eq!(
                rdata["status"], "acknowledged",
                "resting overnight order must reach broker before shutdown: {rdata}"
            );
            previous_day_resting_id = Some(rdata["internal_id"].as_str().unwrap().parse().unwrap());
        }

        // Day 10: close the 2-share multi-day CNC position opened on Day 1.
        if day == 9 {
            let cnc_sell = acct
                .execute(
                    "d9-cnc-sell".into(),
                    IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
                        account_id: ACCOUNT.into(),
                        mode: PAPER,
                        exchange: Exchange::NSE,
                        tradingsymbol: "INFY".into(),
                        side: Side::Sell,
                        product: Product::CNC,
                        order_type: OrderType::Limit,
                        validity: Validity::Day,
                        quantity: 2,
                        price: Some(price("1500.00")),
                        trigger_price: None,
                        planned_stop_price: None,
                        market_protection: None,
                        role: OrderRole::ExitOrStop,
                        request_id: Some("soak-cnc-sell".into()),
                        confirm: true,
                        confirm_warnings: true,
                        override_note: Some("close multi-day CNC carry".into()),
                    })),
                )
                .await;
            assert!(cnc_sell.ok, "Day 10 CNC close failed: {cnc_sell:?}");
        }

        // End-of-day reconciliation must report zero mismatches and intact audit chain.
        let rec = acct
            .execute(
                format!("d{day}-rec"),
                IpcCommand::ReconcileNow {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                },
            )
            .await;
        assert!(rec.ok, "day {} reconcile failed: {rec:?}", day + 1);
        let rec_data = rec.data.unwrap();
        assert_eq!(rec_data["position_mismatches"].as_array().unwrap().len(), 0);
        assert_eq!(rec_data["fill_shortfalls"].as_array().unwrap().len(), 0);

        let doc = acct
            .execute(
                format!("d{day}-doc"),
                IpcCommand::Doctor {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                },
            )
            .await;
        assert!(doc.ok);
        assert_eq!(doc.data.unwrap()["audit_chain"]["ok"], true);
        guard.shutdown();
    }

    assert_eq!(
        distinct_dates.len(),
        10,
        "must exercise 10 distinct IST dates"
    );

    // Final independent verification of the persisted SQLite ledger + anchor after all 10 days.
    let mut final_led =
        Ledger::open(&db_path, key, Box::new(FileAuditAnchor::new(&anchor_path))).unwrap();
    let audit = final_led.verify_audit_chain().unwrap();
    assert!(
        audit.entries_checked >= 80,
        "expected >= 80 audited events across 10-day soak, got {}",
        audit.entries_checked
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bounded-memory `MarketHistoryStore` simulating an on-disk store (`C2-3`, `X1-23`): counts
/// every persisted tick per token in O(instruments) memory instead of accumulating unbounded RAM.
struct BoundedCountingStore {
    counts: Mutex<std::collections::HashMap<u64, usize>>,
}

impl BoundedCountingStore {
    fn new() -> Self {
        Self {
            counts: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn count_for(&self, token: u64) -> usize {
        *self.counts.lock().unwrap().get(&token).unwrap_or(&0)
    }

    fn distinct_tokens(&self) -> usize {
        self.counts.lock().unwrap().len()
    }
}

impl MarketHistoryStore for BoundedCountingStore {
    fn backend_kind(&self) -> HistoryBackendKind {
        HistoryBackendKind::DuckDbParquet
    }

    fn append_ticks(&self, ticks: &[TickRecord]) -> Result<TickWriteResult, MarketHistoryError> {
        let mut map = self.counts.lock().unwrap();
        for t in ticks {
            *map.entry(t.instrument_token).or_insert(0) += 1;
        }
        Ok(TickWriteResult {
            inserted: ticks.len(),
            deduplicated: 0,
            late_arrived: 0,
        })
    }

    fn upsert_candles(
        &self,
        candles: &[CandleRecord],
    ) -> Result<CandleWriteResult, MarketHistoryError> {
        Ok(CandleWriteResult {
            inserted: candles.len(),
            updated: 0,
            unchanged: 0,
            ignored_stale: 0,
        })
    }

    fn query_ticks(&self, _query: &TickQuery) -> Result<Vec<TickRecord>, MarketHistoryError> {
        Ok(Vec::new())
    }

    fn query_candles(&self, _query: &CandleQuery) -> Result<Vec<CandleRecord>, MarketHistoryError> {
        Ok(Vec::new())
    }

    fn prune_ticks_before(
        &self,
        _cutoff_utc: chrono::DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError> {
        Ok(PruneResult::default())
    }

    fn health(&self) -> MarketHistoryHealth {
        MarketHistoryHealth {
            backend: HistoryBackendKind::DuckDbParquet,
            durability: HistoryDurability::DurableOnDisk,
            healthy: true,
            total_ticks: self.counts.lock().unwrap().values().sum::<usize>() as u64,
            total_candles: 0,
            last_error: None,
        }
    }
}

/// Sustained time-paced `NFR-3` benchmark test: 3,000 subscribed instruments receiving 20 waves of
/// ticks (60,000 total updates) at an independent cadence with **ZERO producer-side flushes**
/// during ingestion (`C2-3`, `X1-23`), verifying:
/// - Zero dropped ticks and zero write errors across a 4,096-slot bounded off-path queue
/// - 100% latest-tick accuracy across all 3,000 instruments
/// - Strictly bounded retained state (`3,000` instruments, zero unbounded growth between early and
///   late waves)
#[test]
fn nfr3_sustained_3000_instruments_paced_cadence_zero_drops_and_bounded_state() {
    let now = Utc::now();
    let cal: MarketCalendar = open_test_calendar(now);
    let store = Arc::new(BoundedCountingStore::new());
    // Bounded queue (4,096 << 60,000 total ticks) drained asynchronously by the background writer
    // thread with ZERO producer-side `flush_blocking()` calls during the run!
    let sink = Arc::new(OffPathHistorySink::spawn(
        Arc::clone(&store) as Arc<dyn MarketHistoryStore>,
        4_096,
    ));
    let hub = MarketHub::new(5, cal, Some(Arc::clone(&sink))).with_max_subscriptions(3_000);

    let instruments: Vec<Instrument> = (1..=3_000u64)
        .map(|i| instrument(Exchange::NSE, &format!("SYM{i:04}"), 100_000 + i))
        .collect();
    hub.load_instruments(instruments, Some(now.date_naive()));

    for i in 1..=3_000u64 {
        hub.subscribe(
            Exchange::NSE,
            &format!("SYM{i:04}"),
            SubscriptionPriority::Watchlist,
        );
    }
    assert_eq!(hub.unsubscribed_over_limit(), 0);

    let waves = 20u32;
    let started = Instant::now();
    let mut max_observed_queue_depth = 0usize;
    let mut early_store_tokens = 0usize;

    for wave in 1..=waves {
        let wave_ts = now + Duration::seconds(i64::from(wave));
        for i in 1..=3_000u64 {
            let px_str = format!("{}.00", 100 + wave);
            hub.ingest_tick(
                MarketTick {
                    instrument_token: 100_000 + i,
                    mode: TickMode::Ltp,
                    tradable: true,
                    last_price: Price::from_str_exact(&px_str).unwrap(),
                    last_traded_qty: Some(1),
                    average_traded_price: None,
                    volume_traded: Some(u64::from(wave) * 10),
                    total_buy_qty: None,
                    total_sell_qty: None,
                    open: None,
                    high: None,
                    low: None,
                    close: None,
                    oi: None,
                    oi_day_high: None,
                    oi_day_low: None,
                    last_trade_time_utc: Some(wave_ts),
                    exchange_timestamp_utc: Some(wave_ts),
                    depth_buy: Vec::new(),
                    depth_sell: Vec::new(),
                    received_utc: wave_ts,
                },
                Instant::now(),
            );
            // Independent time cadence (~50ms per 3,000-instrument wave = 60,000 ticks/sec peak,
            // ~20x faster than Kite's real 1Hz 3,000-instrument stream) without ANY producer flush!
            if i % 600 == 0 {
                let h = sink.health();
                let in_flight = h.accepted_ticks.saturating_sub(h.store.total_ticks) as usize;
                max_observed_queue_depth = max_observed_queue_depth.max(in_flight);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if wave == 4 {
            early_store_tokens = store.distinct_tokens();
        }
    }
    let ingest_elapsed = started.elapsed();

    // Single final drain after ingestion finishes to verify every single tick was persisted.
    sink.flush_blocking().unwrap();

    // 1) Every one of the 3,000 instruments holds wave 20's exact latest price.
    let expected_last = Price::from_str_exact(&format!("{}.00", 100 + waves)).unwrap();
    for i in 1..=3_000u64 {
        let q = hub
            .quote_snapshot(
                Exchange::NSE,
                &format!("SYM{i:04}"),
                false,
                now + Duration::seconds(i64::from(waves) + 1),
                Instant::now(),
            )
            .expect("every subscribed instrument must have its latest quote");
        assert_eq!(q.last_price, expected_last);
    }

    // 2) Off-path history sink sustained all 60,000 ticks with ZERO drops & ZERO write errors.
    let health = sink.health();
    assert_eq!(
        health.dropped_ticks, 0,
        "history sink dropped ticks under independent cadence: {health:?}"
    );
    assert_eq!(
        health.write_errors, 0,
        "history sink had write errors: {health:?}"
    );
    assert!(
        max_observed_queue_depth <= 4_096,
        "queue depth must stay within bounded capacity: {max_observed_queue_depth}"
    );

    // 3) Every instrument received all 20 waves and retained cardinality stayed flat (3,000 == 3,000).
    assert_eq!(early_store_tokens, 3_000);
    assert_eq!(store.distinct_tokens(), 3_000);
    for tok in [100_001u64, 101_500u64, 103_000u64] {
        assert_eq!(
            store.count_for(tok),
            waves as usize,
            "expected all {waves} waves persisted for token {tok}"
        );
    }

    assert!(
        ingest_elapsed.as_secs() < 15,
        "60,000 paced ticks took unexpectedly long: {ingest_elapsed:?}"
    );
}

/// Samples the current process resident set size (RSS) in KiB using `ps` (zero `unsafe`).
fn sample_process_rss_kib() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .expect("ps -o rss= -p <pid> must execute");
    assert!(
        out.status.success(),
        "ps RSS query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .expect("ps RSS output must be numeric KiB")
}

/// On-request full-session `NFR-3` endurance & steady-state memory bound test (`C4-2`, `X1-23`).
///
/// Run with:
/// `cargo test --release -p om-core --test soak_harness -- --ignored nfr3_full_session --nocapture`
/// Override wave count with `OM_NFR3_WAVES` (default `2_250` waves x 10s = 375 simulated minutes
/// = full 6.25-hour NSE trading session across 3,000 instruments = 6.75M ticks and 375 1-minute
/// candle rollovers). Asserts zero drops, bounded hub state, and real process RSS growth
/// `<= 64 MiB` between warm-up (wave 30), midpoint, and end of session.
#[test]
#[ignore = "full-session 3,000-instrument endurance + RSS check; run on request with --ignored"]
fn nfr3_full_session_3000_instruments_endurance_and_rss_bound() {
    let waves: u32 = std::env::var("OM_NFR3_WAVES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_250);
    assert!(waves >= 60, "OM_NFR3_WAVES must be >= 60 for RSS sampling");
    let now = Utc::now();
    let cal = open_test_calendar(now);
    let store = Arc::new(BoundedCountingStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(
        Arc::clone(&store) as Arc<dyn MarketHistoryStore>,
        16_384,
    ));
    let hub = MarketHub::new(5, cal, Some(Arc::clone(&sink))).with_max_subscriptions(3_000);
    let instruments: Vec<Instrument> = (1..=3_000u64)
        .map(|i| instrument(Exchange::NSE, &format!("SYM{i:04}"), 100_000 + i))
        .collect();
    hub.load_instruments(instruments, Some(now.date_naive()));
    for i in 1..=3_000u64 {
        hub.subscribe(
            Exchange::NSE,
            &format!("SYM{i:04}"),
            SubscriptionPriority::Watchlist,
        );
    }

    let started = Instant::now();
    let warmup_wave = 30u32;
    let mid_wave = waves / 2;
    let mut early_tokens = 0usize;
    let mut rss_warmup_kib = 0u64;
    let mut rss_mid_kib = 0u64;
    for wave in 1..=waves {
        // Advance 10 simulated seconds per wave -> 2,250 waves = 22,500s (375 simulated minutes =
        // 6.25h full NSE session, exercising 375 1-minute candle rollovers across 3,000 symbols).
        let wave_ts = now + Duration::seconds(i64::from(wave) * 10);
        for i in 1..=3_000u64 {
            let px_str = format!("{}.00", 100 + (wave % 50));
            hub.ingest_tick(
                MarketTick {
                    instrument_token: 100_000 + i,
                    mode: TickMode::Ltp,
                    tradable: true,
                    last_price: Price::from_str_exact(&px_str).unwrap(),
                    last_traded_qty: Some(1),
                    average_traded_price: None,
                    volume_traded: Some(u64::from(wave) * 10),
                    total_buy_qty: None,
                    total_sell_qty: None,
                    open: None,
                    high: None,
                    low: None,
                    close: None,
                    oi: None,
                    oi_day_high: None,
                    oi_day_low: None,
                    last_trade_time_utc: Some(wave_ts),
                    exchange_timestamp_utc: Some(wave_ts),
                    depth_buy: Vec::new(),
                    depth_sell: Vec::new(),
                    received_utc: wave_ts,
                },
                Instant::now(),
            );
            if i % 1_500 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        if wave == warmup_wave {
            sink.flush_blocking().unwrap();
            early_tokens = store.distinct_tokens();
            rss_warmup_kib = sample_process_rss_kib();
        } else if wave == mid_wave {
            sink.flush_blocking().unwrap();
            rss_mid_kib = sample_process_rss_kib();
        }
    }
    hub.store_all_candles(now + Duration::seconds(i64::from(waves) * 10 + 60));
    sink.flush_blocking().unwrap();
    let rss_end_kib = sample_process_rss_kib();
    let elapsed = started.elapsed();

    let delta_mid_kib = rss_mid_kib.saturating_sub(rss_warmup_kib);
    let delta_end_kib = rss_end_kib.saturating_sub(rss_warmup_kib);
    let max_allowed_delta_kib = 64 * 1024; // 64 MiB steady-state growth ceiling

    eprintln!(
        "NFR-3 full-session endurance: waves={} ({} sim min, {} ticks) elapsed={:.2?} \
         rss_warmup={:.1} MiB rss_mid={:.1} MiB (+{:.1} MiB) rss_end={:.1} MiB (+{:.1} MiB)",
        waves,
        (u64::from(waves) * 10) / 60,
        u64::from(waves) * 3_000,
        elapsed,
        rss_warmup_kib as f64 / 1024.0,
        rss_mid_kib as f64 / 1024.0,
        delta_mid_kib as f64 / 1024.0,
        rss_end_kib as f64 / 1024.0,
        delta_end_kib as f64 / 1024.0,
    );

    let health = sink.health();
    assert_eq!(
        health.dropped_ticks, 0,
        "endurance run dropped ticks: {health:?}"
    );
    assert_eq!(
        health.write_errors, 0,
        "endurance run write errors: {health:?}"
    );
    assert_eq!(early_tokens, 3_000);
    assert_eq!(store.distinct_tokens(), 3_000);
    assert_eq!(store.count_for(100_001), waves as usize);
    assert_eq!(store.count_for(103_000), waves as usize);
    assert!(
        delta_end_kib <= max_allowed_delta_kib,
        "process RSS grew by {:.1} MiB (warmup={:.1} MiB, mid={:.1} MiB, end={:.1} MiB), exceeding 64 MiB ceiling",
        delta_end_kib as f64 / 1024.0,
        rss_warmup_kib as f64 / 1024.0,
        rss_mid_kib as f64 / 1024.0,
        rss_end_kib as f64 / 1024.0,
    );
}
