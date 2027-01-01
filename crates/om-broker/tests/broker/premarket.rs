use super::*;

#[test]
fn premarket_blocks_mode_mismatch_stale_zero_margins_and_unverifiable_live_clock() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    let paper_session = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Paper,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(now),
        expires_utc: Some(now + Duration::hours(20)),
        message: "Signed in".into(),
    };
    let old_zero_margins = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::ZERO,
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::ZERO,
        },
        commodity: None,
        fetched_utc: now - Duration::days(2),
    };

    // Live check with Paper session + 2-day-old zero margins MUST fail BOTH session and margins!
    let r1 = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &paper_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 20, now)),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: None,
        feed_healthy: true,
        margins: Ok(&old_zero_margins),
    });
    assert_eq!(r1.verdict, PreMarketVerdict::Blocked);
    assert_eq!(
        r1.checks.iter().find(|c| c.id == "session").unwrap().status,
        CheckStatus::Fail
    );
    assert_eq!(
        r1.checks.iter().find(|c| c.id == "margins").unwrap().status,
        CheckStatus::Fail
    );

    // Unverifiable clock in Live mode MUST halt automation!
    let mut live_session = paper_session.clone();
    live_session.mode = TradingMode::Live;
    let fresh_live_margins = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000").unwrap(),
        },
        commodity: None,
        fetched_utc: now - Duration::seconds(5),
    };
    let r2 = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: None,
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: None,
        feed_healthy: true,
        margins: Ok(&fresh_live_margins),
    });
    assert_eq!(r2.verdict, PreMarketVerdict::HaltAutomation);
    assert!(r2.halt_automation);
}

#[test]
fn premarket_uses_sntp_offset_not_elapsed_time_and_rejects_high_rtt() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let cal =
        MarketCalendar::from_toml_str(include_str!("../../../../config/holidays.toml")).unwrap();

    let live_session = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(now),
        expires_utc: Some(now + Duration::hours(20)),
        message: "Signed in".into(),
    };
    let fresh_margins = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000").unwrap(),
        },
        commodity: None,
        fetched_utc: now - Duration::seconds(5),
    };

    // 1) A perfect clock (offset=0ms, rtt=25ms) measured 3 SECONDS BEFORE run_premarket_checks
    //    MUST return Ready (elapsed wall time since measurement must NOT count as drift)!
    let measured_3s_ago = SntpMeasurement::from_offset_ms(0, 25, now - Duration::seconds(3));
    let r_ok = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(measured_3s_ago),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(r_ok.verdict, PreMarketVerdict::Ready);
    assert!(!r_ok.halt_automation);
    assert_eq!(
        r_ok.checks
            .iter()
            .find(|c| c.id == "clock_drift")
            .unwrap()
            .status,
        CheckStatus::Pass
    );

    // 2) High round-trip delay (> MAX_SNTP_ROUND_TRIP_DELAY_MS) MUST be rejected as unreliable
    //    even if offset_ms looks tiny!
    let high_rtt = SntpMeasurement::from_offset_ms(5, MAX_SNTP_ROUND_TRIP_DELAY_MS + 500, now);
    let r_rtt = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(high_rtt),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(r_rtt.verdict, PreMarketVerdict::HaltAutomation);
    assert!(r_rtt.halt_automation);

    // 3) Actual clock offset exceeding clock_halt_automation_drift_ms halts automation cleanly.
    let bad_offset = SntpMeasurement::from_offset_ms(-2_500, 20, now);
    let r_drift = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(bad_offset),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(r_drift.verdict, PreMarketVerdict::HaltAutomation);
    assert!(r_drift.halt_automation);
}

#[test]
fn holidays_2026_2027_first_download_guards_and_quarantined_duplicates() {
    // 1) Config/holidays.toml covers 2026 & 2027 across NSE/NFO/BSE/BFO/CDS/MCX,
    //    including 2027-01-26 Republic Day, 2026-11-08 Diwali Muhurat, MCX evening-only Holi,
    //    and CDS Annual Bank Closing!
    let cal =
        MarketCalendar::from_toml_str(include_str!("../../../../config/holidays.toml")).unwrap();
    assert!(cal.has_coverage_for_year(2026));
    assert!(cal.has_coverage_for_year(2027));
    assert!(!cal.has_coverage_for_year(2028));

    // 2027-01-26 Republic Day: confirmed closed across all 6 exchanges (NSE/BSE/NFO/BFO/CDS/MCX)
    let rep_2027 = DateTime::parse_from_rfc3339("2027-01-26T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for ex in [
        Exchange::NSE,
        Exchange::NFO,
        Exchange::BSE,
        Exchange::BFO,
        Exchange::CDS,
        Exchange::MCX,
    ] {
        assert_eq!(
            market_hours_status_ist(ex, rep_2027, &cal),
            MarketHoursStatus::Closed,
            "{ex} must be confirmed closed on 2027-01-26"
        );
        assert!(!is_within_market_hours_ist(ex, rep_2027, &cal));
    }

    // 2027 full CDS & MCX circular coverage (table-driven: NSE/CD/78114 & MCX/TRD/719/2026).
    let cds_2027_holidays = [
        "2027-01-26",
        "2027-02-19",
        "2027-03-10",
        "2027-03-22",
        "2027-03-26",
        "2027-04-01",
        "2027-04-07",
        "2027-04-14",
        "2027-04-15",
        "2027-04-19",
        "2027-05-17",
        "2027-05-20",
        "2027-06-16",
    ];
    for date in cds_2027_holidays {
        let ts = DateTime::parse_from_rfc3339(&format!("{date}T11:00:00+05:30"))
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            market_hours_status_ist(Exchange::CDS, ts, &cal),
            MarketHoursStatus::Closed,
            "CDS must be closed on {date}"
        );
    }
    for cds_only in ["2027-02-19", "2027-04-01", "2027-04-07", "2027-05-20"] {
        let ts = DateTime::parse_from_rfc3339(&format!("{cds_only}T11:00:00+05:30"))
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            market_hours_status_ist(Exchange::NSE, ts, &cal),
            MarketHoursStatus::Open,
            "NSE must be open on CDS-only holiday {cds_only}"
        );
    }
    // MCX full-day closures (Jan 26, Mar 26)
    for mcx_closed in ["2027-01-26", "2027-03-26"] {
        for hour in ["11:00", "19:00"] {
            let ts = DateTime::parse_from_rfc3339(&format!("{mcx_closed}T{hour}:00+05:30"))
                .unwrap()
                .with_timezone(&Utc);
            assert_eq!(
                market_hours_status_ist(Exchange::MCX, ts, &cal),
                MarketHoursStatus::Closed,
                "MCX must be closed on {mcx_closed} {hour} IST"
            );
        }
    }
    // MCX 2027-01-01 New Year Day: morning Open (11:00), evening Closed (19:00)
    assert_eq!(
        market_hours_status_ist(
            Exchange::MCX,
            DateTime::parse_from_rfc3339("2027-01-01T11:00:00+05:30")
                .unwrap()
                .with_timezone(&Utc),
            &cal
        ),
        MarketHoursStatus::Open
    );
    assert_eq!(
        market_hours_status_ist(
            Exchange::MCX,
            DateTime::parse_from_rfc3339("2027-01-01T19:00:00+05:30")
                .unwrap()
                .with_timezone(&Utc),
            &cal
        ),
        MarketHoursStatus::Closed
    );
    // MCX 2027 evening-only sessions: morning Closed (11:00), evening Open (19:00)
    for mcx_evening in [
        "2027-03-10",
        "2027-03-22",
        "2027-04-14",
        "2027-04-15",
        "2027-04-19",
        "2027-05-17",
        "2027-06-16",
    ] {
        let am = DateTime::parse_from_rfc3339(&format!("{mcx_evening}T11:00:00+05:30"))
            .unwrap()
            .with_timezone(&Utc);
        let pm = DateTime::parse_from_rfc3339(&format!("{mcx_evening}T19:00:00+05:30"))
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            market_hours_status_ist(Exchange::MCX, am, &cal),
            MarketHoursStatus::Closed,
            "MCX morning must be closed on {mcx_evening}"
        );
        assert_eq!(
            market_hours_status_ist(Exchange::MCX, pm, &cal),
            MarketHoursStatus::Open,
            "MCX evening must be open on {mcx_evening}"
        );
    }

    // 2026-11-08 Sunday Diwali Muhurat Trading: common confirmed continuous window ends 15:15
    // for NSE/BSE (before CAS closing auction), 15:30 for MCX/CDS, and 15:40 for NFO/BFO.
    let muhurat_2026 = DateTime::parse_from_rfc3339("2026-11-08T14:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for ex in [
        Exchange::NSE,
        Exchange::BSE,
        Exchange::NFO,
        Exchange::MCX,
        Exchange::BFO,
    ] {
        assert_eq!(
            market_hours_status_ist(ex, muhurat_2026, &cal),
            MarketHoursStatus::Open,
            "{ex} must be confirmed Open during 2026-11-08 Diwali Muhurat"
        );
        assert!(is_within_market_hours_ist(ex, muhurat_2026, &cal));
    }
    let muhurat_1520 = DateTime::parse_from_rfc3339("2026-11-08T15:20:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::NSE, muhurat_1520, &cal),
        MarketHoursStatus::Closed,
        "NSE must be Closed at 15:20 IST (common continuous window ends 15:15 for CAS)"
    );
    assert_eq!(
        market_hours_status_ist(Exchange::BSE, muhurat_1520, &cal),
        MarketHoursStatus::Closed,
        "BSE must be Closed at 15:20 IST (common continuous window ends 15:15 for CAS)"
    );
    assert_eq!(
        market_hours_status_ist(Exchange::NFO, muhurat_1520, &cal),
        MarketHoursStatus::Open
    );
    let muhurat_1535 = DateTime::parse_from_rfc3339("2026-11-08T15:35:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, muhurat_1535, &cal),
        MarketHoursStatus::Closed
    );
    assert_eq!(
        market_hours_status_ist(Exchange::NFO, muhurat_1535, &cal),
        MarketHoursStatus::Open
    );

    // 2027-10-29 Diwali Muhurat Trading remains provisional (`confirmed = false`), so
    // `market_hours_status_ist` reports `UncertainProvisional` (never blindly `Open`)!
    let muhurat_2027 = DateTime::parse_from_rfc3339("2027-10-29T18:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for ex in [Exchange::NSE, Exchange::MCX, Exchange::BFO] {
        assert_eq!(
            market_hours_status_ist(ex, muhurat_2027, &cal),
            MarketHoursStatus::UncertainProvisional {
                in_provisional_window: true
            }
        );
        assert!(!is_within_market_hours_ist(ex, muhurat_2027, &cal));
    }

    // 2026-03-03 Holi: NSE closed, MCX morning closed (11:00 IST), MCX evening open (19:00 IST)
    let holi_am = DateTime::parse_from_rfc3339("2026-03-03T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let holi_pm = DateTime::parse_from_rfc3339("2026-03-03T19:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert!(!is_within_market_hours_ist(Exchange::NSE, holi_am, &cal));
    assert!(!is_within_market_hours_ist(Exchange::MCX, holi_am, &cal));
    assert!(is_within_market_hours_ist(Exchange::MCX, holi_pm, &cal));

    // 2026-04-01 Annual Bank Closing: CDS closed, NSE open
    let bank_close = DateTime::parse_from_rfc3339("2026-04-01T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert!(!is_within_market_hours_ist(Exchange::CDS, bank_close, &cal));
    assert!(is_within_market_hours_ist(Exchange::NSE, bank_close, &cal));

    // Missing-year coverage triggers a visible pre-market warning in 2028!
    let cfg = OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let now_2028 = DateTime::parse_from_rfc3339("2028-01-10T10:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let today_2028 = NaiveDate::from_ymd_opt(2028, 1, 10).unwrap();
    let paper_session = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Paper,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(now_2028),
        expires_utc: Some(now_2028 + Duration::hours(20)),
        message: "Signed in".into(),
    };
    let fresh_margins = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("100000").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("100000").unwrap(),
        },
        commodity: None,
        fetched_utc: now_2028 - Duration::seconds(5),
    };
    let rep_2028 = run_premarket_checks(&PreMarketInputs {
        now_utc: now_2028,
        mode: TradingMode::Paper,
        config: &cfg,
        session: &paper_session,
        observed_egress_ip: None,
        registered_static_ips: &[],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, now_2028)),
        instrument_master_valid_date: Some(today_2028),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[408065],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(rep_2028.verdict, PreMarketVerdict::ReadyWithWarnings);
    assert_eq!(
        rep_2028
            .checks
            .iter()
            .find(|c| c.id == "holiday_calendar")
            .unwrap()
            .status,
        CheckStatus::Warn
    );
    // Conflicting duplicates also trigger a visible pre-market warning!
    let inst_check = rep_2028
        .checks
        .iter()
        .find(|c| c.id == "instruments")
        .unwrap();
    assert_eq!(inst_check.status, CheckStatus::Warn);
    assert!(inst_check.detail.contains("408065"));

    // 2) Default InstrumentRefreshGuard rejects a 100-row NSE-only first download
    //    AND rejects a download missing required traded exchanges!
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let mut csv_100_nse = String::from(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
    );
    for i in 1..=100u64 {
        csv_100_nse.push_str(&format!("{i},{i},NSE{i},NSE{i},100,,0,0.05,1,EQ,NSE,NSE\n"));
    }
    let r100 = parse_kite_instruments_csv(&csv_100_nse, today).unwrap();
    let ledger = Ledger::open_in_memory(SecretString::new("audit-key"), None).unwrap();
    assert!(
        validate_and_save_instruments(&ledger, &r100, &InstrumentRefreshGuard::default(),).is_err()
    );

    // Even if total threshold is lowered to 50, requiring MCX >= 5 rejects NSE-only first download!
    let mut req_ex = std::collections::HashMap::new();
    req_ex.insert(Exchange::NSE, 10);
    req_ex.insert(Exchange::MCX, 5);
    let ex_guard = InstrumentRefreshGuard::with_min_instruments(50).with_min_per_exchange(req_ex);
    let err = validate_and_save_instruments(&ledger, &r100, &ex_guard).unwrap_err();
    assert!(err.to_string().contains("MCX"), "got: {err}");

    // 3) Conflicting duplicate token (lot size 50 vs 75) is NEVER saved to SQLite!
    let conflict_csv = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,50,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,75,EQ,NSE,NSE\n";
    let conflict_rep = parse_kite_instruments_csv(conflict_csv, today).unwrap();
    assert_eq!(conflict_rep.conflicting_duplicates, vec![408065]);
    let saved = validate_and_save_instruments(
        &ledger,
        &conflict_rep,
        &InstrumentRefreshGuard::with_min_instruments(1),
    )
    .unwrap();
    assert_eq!(saved, 1);
    let loaded = ledger.load_instruments().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].instrument_token, 738561);
}

#[test]
fn stale_clock_missing_calendar_and_unconfirmed_muhurat_warnings() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let cal =
        MarketCalendar::from_toml_str(include_str!("../../../../config/holidays.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    let live_session = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(now),
        expires_utc: Some(now + Duration::hours(20)),
        message: "Signed in".into(),
    };
    let fresh_margins = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000").unwrap(),
        },
        commodity: None,
        fetched_utc: now - Duration::seconds(5),
    };

    // 1) Stale clock measurement (taken 2 days ago) MUST halt automation in Live mode!
    let two_days_old_clock = SntpMeasurement::from_offset_ms(0, 15, now - Duration::days(2));
    let r_stale_clock = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(two_days_old_clock),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(r_stale_clock.verdict, PreMarketVerdict::HaltAutomation);
    assert!(r_stale_clock.halt_automation);

    // 2) Calendar: None in Live MUST NOT return Ready; it warns on holiday_calendar!
    let r_no_cal = run_premarket_checks(&PreMarketInputs {
        now_utc: now,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, now)),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: None,
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(r_no_cal.verdict, PreMarketVerdict::ReadyWithWarnings);
    assert_eq!(
        r_no_cal
            .checks
            .iter()
            .find(|c| c.id == "holiday_calendar")
            .unwrap()
            .status,
        CheckStatus::Warn
    );

    // 3) Approaching unconfirmed Diwali Muhurat session (2027-10-29) warns!
    let (check_ts, check_date, expected_muhurat) =
        ("2027-10-20T09:00:00+05:30", (2027, 10, 20), "2027-10-29");
    let ts = DateTime::parse_from_rfc3339(check_ts)
        .unwrap()
        .with_timezone(&Utc);
    let d = NaiveDate::from_ymd_opt(check_date.0, check_date.1, check_date.2).unwrap();
    let mut s = live_session.clone();
    s.login_utc = Some(ts);
    s.expires_utc = Some(ts + Duration::hours(20));
    let mut m = fresh_margins.clone();
    m.fetched_utc = ts - Duration::seconds(5);
    let rep = run_premarket_checks(&PreMarketInputs {
        now_utc: ts,
        mode: TradingMode::Live,
        config: &cfg,
        session: &s,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, ts)),
        instrument_master_valid_date: Some(d),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&m),
    });
    assert_eq!(rep.verdict, PreMarketVerdict::ReadyWithWarnings);
    let cal_item = rep
        .checks
        .iter()
        .find(|c| c.id == "holiday_calendar")
        .unwrap();
    assert_eq!(cal_item.status, CheckStatus::Warn);
    assert!(
        cal_item.detail.contains(expected_muhurat),
        "expected warning to mention {expected_muhurat}, got: {}",
        cal_item.detail
    );
}
