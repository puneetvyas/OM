use super::*;

#[test]
fn ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar() {
    let now = fixed_now();

    // Frame with 1 valid 8B LTP, 1 unknown 16B packet, and 1 valid 8B LTP -> keeps both valid ticks!
    let mut frame = Vec::new();
    frame.extend_from_slice(&3u16.to_be_bytes());
    // Packet 1 (8B LTP)
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&408065u32.to_be_bytes());
    frame.extend_from_slice(&150_000i32.to_be_bytes());
    // Packet 2 (16B unknown)
    frame.extend_from_slice(&16u16.to_be_bytes());
    frame.extend_from_slice(&[0u8; 16]);
    // Packet 3 (8B LTP)
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&738561u32.to_be_bytes());
    frame.extend_from_slice(&250_000i32.to_be_bytes());

    let decoded = parse_kite_binary_frame(&frame, now).unwrap();
    assert_eq!(decoded.ticks.len(), 2);
    assert_eq!(decoded.skipped_unknown_packets, 1);
    assert_eq!(decoded.ticks[0].mode, TickMode::Ltp);
    assert_eq!(decoded.ticks[1].instrument_token, 738561);

    // WS order postback preserves status_message and surfaces unsupported MTF cleanly!
    let ws_mtf = serde_json::json!({
        "type": "order",
        "data": {
            "order_id": "O-MTF",
            "exchange": "NSE",
            "tradingsymbol": "INFY",
            "transaction_type": "BUY",
            "product": "MTF",
            "order_type": "LIMIT",
            "quantity": 10,
            "filled_quantity": 0,
            "price": 1500,
            "status": "OPEN"
        }
    })
    .to_string();
    assert!(matches!(
        parse_kite_ws_text_postback(&ws_mtf, now).unwrap(),
        WsTextPostback::UnsupportedOrder(_)
    ));

    // Registered token that has NEVER ticked is immediately NoTickReceived & stale during market hours!
    let mut cal = MarketCalendar::default();
    let holiday = NaiveDate::from_ymd_opt(2026, 1, 26).unwrap(); // Republic Day Monday
    cal.add_holiday(Exchange::NSE, holiday);
    let budget_sat = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(); // Sunday special Budget session
    cal.add_special_session(
        Exchange::NSE,
        budget_sat,
        NaiveTime::from_hms_opt(9, 15, 0).unwrap(),
        NaiveTime::from_hms_opt(15, 30, 0).unwrap(),
    );
    let mut tracker = StalenessTracker::with_calendar(5, cal.clone());
    let mono_now = std::time::Instant::now();
    tracker.register_token(408065, Exchange::NSE);
    assert_eq!(
        tracker.freshness(408065, now, mono_now),
        TickFreshness::NoTickReceived
    );
    assert!(tracker.is_stale(408065, now, mono_now));

    // MCX US-DST seasonal close (23:55 IST in winter Dec 31, 23:30 IST in summer Jul 15)
    let mcx_winter_2345 = DateTime::parse_from_rfc3339("2026-12-31T23:45:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let mcx_summer_2345 = DateTime::parse_from_rfc3339("2026-07-15T23:45:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert!(!is_us_dst_date(
        NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
    ));
    assert!(is_us_dst_date(
        NaiveDate::from_ymd_opt(2026, 7, 15).unwrap()
    ));
    assert!(is_within_market_hours_ist(
        Exchange::MCX,
        mcx_winter_2345,
        &cal
    ));
    assert!(!is_within_market_hours_ist(
        Exchange::MCX,
        mcx_summer_2345,
        &cal
    ));

    // Holiday is closed; special weekend session is open & enforces staleness!
    let rep_day_11am = DateTime::parse_from_rfc3339("2026-01-26T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        tracker.freshness(408065, rep_day_11am, mono_now),
        TickFreshness::MarketClosed
    );
    let budget_11am = DateTime::parse_from_rfc3339("2026-02-01T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        tracker.freshness(408065, budget_11am, mono_now),
        TickFreshness::NoTickReceived
    );
    assert!(tracker.is_stale(408065, budget_11am, mono_now));

    // Postback buffer & allocator smoke check
    let mut buf = WsPostbackBuffer::default();
    buf.start_buffering();
    assert!(buf.is_buffering());
    assert!(buf.finish_and_drain().is_empty());
    let alloc = SubscriptionAllocator::new(2, 1).allocate(&[
        (1, SubscriptionPriority::Watchlist),
        (2, SubscriptionPriority::OpenPositionOrOrder),
        (3, SubscriptionPriority::ActivePanel),
    ]);
    assert_eq!(alloc.connections[0], vec![2, 3]);
    assert_eq!(alloc.dropped_tokens, vec![1]);
}

#[test]
fn decodes_kite_binary_ltp_full_5_level_depth_and_cds_currency_scale() {
    let now = fixed_now();
    assert!(parse_kite_binary_frame(&[0x00], now)
        .unwrap()
        .ticks
        .is_empty());

    let mut frame = Vec::new();
    frame.extend_from_slice(&2u16.to_be_bytes());

    // Packet 1 (8 bytes): CDS token (segment 3 -> scale 7 -> 83.2550000)
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&((1000u32 << 8) | 3).to_be_bytes());
    frame.extend_from_slice(&832_550_000i32.to_be_bytes());

    // Packet 2 (184 bytes): NSE Full mode with 5-level depth
    frame.extend_from_slice(&184u16.to_be_bytes());
    frame.extend_from_slice(&408065u32.to_be_bytes());
    frame.extend_from_slice(&150_050i32.to_be_bytes());
    frame.extend_from_slice(&25u32.to_be_bytes());
    frame.extend_from_slice(&149_825i32.to_be_bytes());
    frame.extend_from_slice(&1_234_567u32.to_be_bytes());
    frame.extend_from_slice(&50_000u32.to_be_bytes());
    frame.extend_from_slice(&45_000u32.to_be_bytes());
    frame.extend_from_slice(&149_000i32.to_be_bytes());
    frame.extend_from_slice(&151_000i32.to_be_bytes());
    frame.extend_from_slice(&148_500i32.to_be_bytes());
    frame.extend_from_slice(&149_200i32.to_be_bytes());
    frame.extend_from_slice(&1_766_822_400u32.to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes());
    frame.extend_from_slice(&1_766_822_401u32.to_be_bytes());
    for i in 0..5u32 {
        frame.extend_from_slice(&(100 + i * 10).to_be_bytes());
        frame.extend_from_slice(&(150_000 - (i as i32) * 5).to_be_bytes());
        frame.extend_from_slice(&(3 + i as u16).to_be_bytes());
        frame.extend_from_slice(&0u16.to_be_bytes());
    }
    for i in 0..5u32 {
        frame.extend_from_slice(&(200 + i * 10).to_be_bytes());
        frame.extend_from_slice(&(150_050 + (i as i32) * 5).to_be_bytes());
        frame.extend_from_slice(&(4 + i as u16).to_be_bytes());
        frame.extend_from_slice(&0u16.to_be_bytes());
    }

    let decoded = parse_kite_binary_frame(&frame, now).unwrap();
    assert_eq!(decoded.skipped_unknown_packets, 0);
    assert_eq!(decoded.ticks.len(), 2);
    assert_eq!(
        decoded.ticks[0].last_price,
        Price::from_str_exact("83.2550000").unwrap()
    );
    assert_eq!(decoded.ticks[1].mode, TickMode::Full);
    assert_eq!(decoded.ticks[1].depth_buy.len(), 5);
    assert_eq!(decoded.ticks[1].depth_sell.len(), 5);
    assert_eq!(
        decoded.ticks[1].depth_sell[4].price,
        Price::from_str_exact("1500.70").unwrap()
    );
    // Truncated packet still fails cleanly
    assert!(parse_kite_binary_frame(&frame[..frame.len() - 5], now).is_err());
}

#[test]
fn sntp_rejects_li3_stratum16_originate_mismatch_and_computes_offset() {
    let t1 = fixed_now();
    let t2 = t1 + Duration::milliseconds(1020);
    let t3 = t2 + Duration::milliseconds(2);
    let t4 = t1 + Duration::milliseconds(42);

    let mut req = [0u8; 48];
    req[0] = 0x23;
    let t1_wire: [u8; 8] = {
        let reply = encode_sntp_server_reply(t1);
        reply[40..48].try_into().unwrap()
    };
    req[40..48].copy_from_slice(&t1_wire);

    let good = encode_sntp_server_reply_for_request(&req, t2, t3);
    let meas = decode_sntp_measurement(&good, &t1_wire, t1, t4).unwrap();
    assert_eq!(meas.offset_ms, 1000);
    assert_eq!(meas.round_trip_delay_ms, 40);
    assert_eq!(meas.stratum, 2);

    // Reject LI=3 (unsynchronized alarm)
    let mut bad_li = good;
    bad_li[0] = (3 << 6) | (4 << 3) | 4;
    assert!(decode_sntp_measurement(&bad_li, &t1_wire, t1, t4).is_err());

    // Reject stratum=16 (unsynchronized)
    let mut bad_stratum = good;
    bad_stratum[1] = 16;
    assert!(decode_sntp_measurement(&bad_stratum, &t1_wire, t1, t4).is_err());

    // Reject mismatched originate timestamp
    let bad_origin = [0xAAu8; 8];
    assert!(decode_sntp_measurement(&good, &bad_origin, t1, t4).is_err());

    // Reject backwards server timestamps (t3 < t2)
    let bad_t3_lt_t2 = encode_sntp_server_reply_for_request(&req, t3, t2);
    assert!(decode_sntp_measurement(&bad_t3_lt_t2, &t1_wire, t1, t4).is_err());

    // Parse_oauth_callback_target rejects wrong path and missing status=success
    assert!(
        om_broker::parse_oauth_callback_target("/other?request_token=x&status=success").is_err()
    );
    assert!(om_broker::parse_oauth_callback_target("/callback?request_token=x").is_err());
}

#[test]
fn monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation() {
    let cal =
        MarketCalendar::from_toml_str(include_str!("../../../../config/holidays.toml")).unwrap();
    let market_open = DateTime::parse_from_rfc3339("2026-12-31T10:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let mut tracker = StalenessTracker::with_calendar(5, cal.clone());

    // 1) Future-dated tick (clock rolled backwards by 60s) MUST NOT be Fresh or feed-healthy!
    let t0_mono = std::time::Instant::now();
    tracker.record_tick_mono(408065, Exchange::NSE, market_open, t0_mono);
    assert_eq!(tracker.last_tick_utc(408065), Some(market_open));

    let rolled_back_utc = market_open - Duration::seconds(60);
    assert_eq!(
        tracker.freshness_utc_replay(408065, rolled_back_utc),
        TickFreshness::Stale
    );
    assert!(tracker.is_stale_utc_replay(408065, rolled_back_utc));
    assert!(!tracker.is_feed_healthy_utc_replay(rolled_back_utc));

    // Dual-clock default APIs: BOTH monotonic and wall-clock UTC must agree!
    // 1a) Backward UTC rollback fails closed even when monotonic only moved +2s!
    let t_plus_2s = t0_mono + StdDuration::from_secs(2);
    let t_plus_6s = t0_mono + StdDuration::from_secs(6);
    assert_eq!(
        tracker.freshness(408065, rolled_back_utc, t_plus_2s),
        TickFreshness::Stale
    );
    assert!(!tracker.is_feed_healthy(rolled_back_utc, t_plus_2s));
    assert_eq!(
        tracker.stale_tokens(rolled_back_utc, t_plus_2s),
        vec![408065]
    );

    // 1b) Normal advance (+2s on both clocks) is Fresh & healthy; +6s is Stale!
    assert_eq!(
        tracker.freshness(408065, market_open + Duration::seconds(2), t_plus_2s),
        TickFreshness::Fresh
    );
    assert!(tracker.is_feed_healthy(market_open + Duration::seconds(2), t_plus_2s));
    assert!(tracker
        .stale_tokens(market_open + Duration::seconds(2), t_plus_2s)
        .is_empty());
    assert_eq!(
        tracker.freshness(408065, market_open + Duration::seconds(6), t_plus_6s),
        TickFreshness::Stale
    );
    assert!(tracker.is_stale(408065, market_open + Duration::seconds(6), t_plus_6s));

    // 1c) Wall clock jumped +1 hour while Instant only moved +1s!
    let after_1h_sleep_utc = market_open + Duration::hours(1);
    let after_1h_sleep_mono = t0_mono + StdDuration::from_secs(1);
    assert_eq!(
        tracker.freshness(408065, after_1h_sleep_utc, after_1h_sleep_mono),
        TickFreshness::Stale
    );
    assert!(tracker.is_stale(408065, after_1h_sleep_utc, after_1h_sleep_mono));
    assert!(!tracker.is_feed_healthy(after_1h_sleep_utc, after_1h_sleep_mono));
    assert_eq!(
        tracker.stale_tokens(after_1h_sleep_utc, after_1h_sleep_mono),
        vec![408065]
    );

    // 1d) 20s monotonic elapsed + 1s UTC elapsed -> ALL default methods agree!
    let utc_plus_1s = market_open + Duration::seconds(1);
    let mono_plus_20s = t0_mono + StdDuration::from_secs(20);
    assert_eq!(
        tracker.freshness(408065, utc_plus_1s, mono_plus_20s),
        TickFreshness::Stale
    );
    assert!(tracker.is_stale(408065, utc_plus_1s, mono_plus_20s));
    assert_eq!(
        tracker.stale_tokens(utc_plus_1s, mono_plus_20s),
        vec![408065]
    );
    assert!(!tracker.is_feed_healthy(utc_plus_1s, mono_plus_20s));

    // 1e) Confirmed MCX/CDS 2027 calendar (MCX/TRD/719/2026, NSE/CD/78114):
    //     - Morning-closed festival day (2027-03-10 11:30 IST) -> Closed / MarketClosed
    //     - Evening session on same day (2027-03-10 19:00 IST) -> Open
    //     - Live pre-market check on 2027-01-04 -> Ready (holiday_calendar Pass)
    let mcx_2027_mar10 = DateTime::parse_from_rfc3339("2027-03-10T11:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, mcx_2027_mar10, &cal),
        MarketHoursStatus::Closed
    );
    let mcx_2027_mar10_pm = DateTime::parse_from_rfc3339("2027-03-10T19:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, mcx_2027_mar10_pm, &cal),
        MarketHoursStatus::Open
    );

    let cfg_2027 =
        OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let jan_4_2027_ts = DateTime::parse_from_rfc3339("2027-01-04T09:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let jan_4_2027 = NaiveDate::from_ymd_opt(2027, 1, 4).unwrap();
    let live_session_2027 = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(jan_4_2027_ts),
        expires_utc: Some(jan_4_2027_ts + Duration::hours(12)),
        message: "Signed in".into(),
    };
    let fresh_margins_2027 = MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: Money::from_str_exact("500000").unwrap(),
            collateral: Money::ZERO,
            used_margin: Money::ZERO,
            net_available: Money::from_str_exact("500000").unwrap(),
        },
        commodity: None,
        fetched_utc: jan_4_2027_ts - Duration::seconds(5),
    };
    let rep_2027 = run_premarket_checks(&PreMarketInputs {
        now_utc: jan_4_2027_ts,
        mode: TradingMode::Live,
        config: &cfg_2027,
        session: &live_session_2027,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, jan_4_2027_ts)),
        instrument_master_valid_date: Some(jan_4_2027),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins_2027),
    });
    assert_eq!(rep_2027.verdict, PreMarketVerdict::Ready);
    let cal_item_2027 = rep_2027
        .checks
        .iter()
        .find(|c| c.id == "holiday_calendar")
        .unwrap();
    assert_eq!(cal_item_2027.status, CheckStatus::Pass);

    // 1f) Provisional-calendar regression fixture (synthetic 2028 MCX & CDS):
    //     - Listed holiday/special session (2028-03-10 11:30 IST) -> UncertainProvisional / UncertainMarketHours
    //     - Regular weekday in hours (2028-01-04 11:00 IST) -> Open / Fresh when ticks arrive
    //     - Regular weekday outside hours (2028-01-05 03:00 IST) -> Closed / MarketClosed
    let provisional_cal = MarketCalendar::from_toml_str(
        r#"
[meta]
covered_years = [2028]

[[provisional_calendars]]
exchange = "MCX"
year = 2028

[[provisional_calendars]]
exchange = "CDS"
year = 2028

[[special_sessions]]
exchange = "MCX"
date = "2028-03-10"
open_ist = "17:00"
close_ist = "23:55"
"#,
    )
    .unwrap();
    let mcx_2028_mar10 = DateTime::parse_from_rfc3339("2028-03-10T11:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, mcx_2028_mar10, &provisional_cal),
        MarketHoursStatus::UncertainProvisional {
            in_provisional_window: false
        }
    );
    let mut prov_tracker = StalenessTracker::with_calendar(5, provisional_cal.clone());
    prov_tracker.record_tick_mono(555001, Exchange::MCX, mcx_2028_mar10, t0_mono);
    assert_eq!(
        prov_tracker.freshness(555001, mcx_2028_mar10, t0_mono),
        TickFreshness::UncertainMarketHours
    );
    assert!(prov_tracker.is_stale(555001, mcx_2028_mar10, t0_mono));

    let regular_2028_open = DateTime::parse_from_rfc3339("2028-01-04T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for (tok, ex) in [(555002u64, Exchange::MCX), (555003u64, Exchange::CDS)] {
        assert_eq!(
            market_hours_status_ist(ex, regular_2028_open, &provisional_cal),
            MarketHoursStatus::Open
        );
        prov_tracker.record_tick_mono(tok, ex, regular_2028_open, t0_mono);
        assert_eq!(
            prov_tracker.freshness(
                tok,
                regular_2028_open + Duration::seconds(1),
                t0_mono + StdDuration::from_secs(1)
            ),
            TickFreshness::Fresh
        );
    }

    let regular_2028_closed = DateTime::parse_from_rfc3339("2028-01-05T03:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, regular_2028_closed, &provisional_cal),
        MarketHoursStatus::Closed
    );
    assert_eq!(
        prov_tracker.freshness(555002, regular_2028_closed, t0_mono),
        TickFreshness::MarketClosed
    );

    let jan_4_2028_ts = DateTime::parse_from_rfc3339("2028-01-04T09:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let jan_4_2028 = NaiveDate::from_ymd_opt(2028, 1, 4).unwrap();
    let live_session_2028 = SessionInfo {
        login_utc: Some(jan_4_2028_ts),
        expires_utc: Some(jan_4_2028_ts + Duration::hours(12)),
        ..live_session_2027.clone()
    };
    let fresh_margins_2028 = MarginsSnapshot {
        fetched_utc: jan_4_2028_ts - Duration::seconds(5),
        ..fresh_margins_2027.clone()
    };
    let rep_2028 = run_premarket_checks(&PreMarketInputs {
        now_utc: jan_4_2028_ts,
        mode: TradingMode::Live,
        config: &cfg_2027,
        session: &live_session_2028,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, jan_4_2028_ts)),
        instrument_master_valid_date: Some(jan_4_2028),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&provisional_cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins_2028),
    });
    assert_eq!(rep_2028.verdict, PreMarketVerdict::ReadyWithWarnings);
    let cal_item_2028 = rep_2028
        .checks
        .iter()
        .find(|c| c.id == "holiday_calendar")
        .unwrap();
    assert_eq!(cal_item_2028.status, CheckStatus::Warn);
    assert!(cal_item_2028.detail.contains("CDS"));
    assert!(cal_item_2028.detail.contains("MCX"));

    // 2) Unconfirmed 2027 Diwali Muhurat date reports UncertainMarketHours (is_stale == true)
    //    and halts automation in Live pre-market checks!
    let muhurat_ts = DateTime::parse_from_rfc3339("2027-10-29T18:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    tracker.record_tick_mono(408065, Exchange::NSE, muhurat_ts, t0_mono);
    assert_eq!(
        tracker.freshness(408065, muhurat_ts, t0_mono),
        TickFreshness::UncertainMarketHours
    );
    assert!(tracker.is_stale(408065, muhurat_ts, t0_mono));
    assert_eq!(
        tracker.freshness_utc_replay(408065, muhurat_ts),
        TickFreshness::UncertainMarketHours
    );

    let cfg = OmConfig::from_toml_str(include_str!("../../../../config/defaults.toml")).unwrap();
    let muhurat_date = NaiveDate::from_ymd_opt(2027, 10, 29).unwrap();
    let live_session = SessionInfo {
        account_id: "test-account".into(),
        mode: TradingMode::Live,
        adapter: BrokerAdapterKind::KiteConnect,
        state: SessionState::SignedIn,
        user_id: Some("AB1234".into()),
        login_utc: Some(muhurat_ts),
        expires_utc: Some(muhurat_ts + Duration::hours(12)),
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
        fetched_utc: muhurat_ts - Duration::seconds(5),
    };
    let rep = run_premarket_checks(&PreMarketInputs {
        now_utc: muhurat_ts,
        mode: TradingMode::Live,
        config: &cfg,
        session: &live_session,
        observed_egress_ip: Some("198.51.100.10"),
        registered_static_ips: &["198.51.100.10".into()],
        clock_measurement: Some(SntpMeasurement::from_offset_ms(0, 15, muhurat_ts)),
        instrument_master_valid_date: Some(muhurat_date),
        instrument_diff: None,
        instrument_conflicting_duplicates: &[],
        calendar: Some(&cal),
        feed_healthy: true,
        margins: Ok(&fresh_margins),
    });
    assert_eq!(rep.verdict, PreMarketVerdict::HaltAutomation);
    assert!(rep.halt_automation);
}
