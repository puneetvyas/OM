use super::*;

#[test]
fn empty_drop_malformed_guards_indices_and_exact_option_type_search() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let csv = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
256265,1001,NIFTY 50,NIFTY 50,24500.0,,0,0,0,EQ,INDICES,NSE\n\
738561,2885,RELIANCE,RELIANCE INDUSTRIES,2500.0,,0,0.05,1,EQ,NSE,NSE\n\
408065,1594,INFY,\"INFOSYS, LTD.\",1500.0,,0,0.05,1,EQ,NSE,NSE\n\
55555555,3333,NIFTY27JAN25500CE,NIFTY,200.0,2027-01-28,25500,0.05,65,CE,NFO-OPT,NFO\n\
55555556,3334,NIFTY27JAN25500PE,NIFTY,180.0,2027-01-28,25500,0.05,65,PE,NFO-OPT,NFO\n";

    let parsed = parse_kite_instruments_csv(csv, today).unwrap();
    assert_eq!(parsed.instruments.len(), 5);
    assert!(parsed.instruments[0].is_index());
    assert_eq!(parsed.instruments[0].tradingsymbol, "NIFTY 50");

    // Searching option_type="CE" returns ONLY NIFTY27JAN25500CE, NEVER RELIANCE!
    let ce_hits = search_instruments(
        &parsed.instruments,
        &InstrumentSearchQuery {
            option_type: Some("CE".into()),
            ..Default::default()
        },
    );
    assert_eq!(ce_hits.len(), 1);
    assert_eq!(ce_hits[0].tradingsymbol, "NIFTY27JAN25500CE");

    // Save 10 instruments to SQLite to test the refresh guards.
    let ledger = Ledger::open_in_memory(SecretString::new("audit-key"), None).unwrap();
    let mut ten = parsed.instruments.clone();
    for i in 0..5u64 {
        let mut extra = parsed.instruments[1].clone();
        extra.instrument_token = 900_000 + i;
        extra.tradingsymbol = format!("STOCK{i}");
        ten.push(extra);
    }
    let test_guard = InstrumentRefreshGuard::with_min_instruments(1);
    validate_and_save_instruments(
        &ledger,
        &InstrumentParseReport {
            instruments: ten,
            skipped_unsupported_exchange: 0,
            skipped_malformed: 0,
            deduplicated_identical: 0,
            conflicting_duplicates: Vec::new(),
        },
        &test_guard,
    )
    .unwrap();
    assert_eq!(ledger.load_instruments().unwrap().len(), 10);

    // 1) Header-only CSV MUST NOT wipe existing rows!
    let header_only = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments(&ledger, &header_only, &test_guard).is_err());
    assert_eq!(ledger.load_instruments().unwrap().len(), 10);

    // 2) >50% row-count drop (10 -> 2) MUST NOT wipe existing rows!
    let shrunk = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         408065,1594,INFY,INFOSYS,1500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments(&ledger, &shrunk, &test_guard).is_err());
    assert_eq!(ledger.load_instruments().unwrap().len(), 10);

    // 3) High malformed ratio (>5%) MUST NOT wipe existing rows!
    let high_bad = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         BADTOK,2885,BROKEN,BROKEN,2500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments(&ledger, &high_bad, &test_guard).is_err());
    assert_eq!(ledger.load_instruments().unwrap().len(), 10);
}

#[test]
fn daily_instrument_diff_flags_lot_tick_expiry_and_freshness() {
    let day1 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    let day2 = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let csv1 = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
408065,1594,INFY,\"INFOSYS, LTD.\",1500.0,,0,0.05,1,EQ,NSE,NSE\n\
12345678,48225,NIFTY26DEC25000CE,NIFTY,120.5,2026-12-31,25000,0.05,75,CE,NFO-OPT,NFO\n";
    let csv2 = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
408065,1594,INFY,\"INFOSYS, LTD.\",1510.0,,0,0.05,1,EQ,NSE,NSE\n\
12345678,48225,NIFTY26DEC25000CE,NIFTY,115.0,2026-12-31,25000,0.10,65,CE,NFO-OPT,NFO\n";
    let r1 = parse_kite_instruments_csv(csv1, day1).unwrap();
    let r2 = parse_kite_instruments_csv(csv2, day2).unwrap();
    let diff = om_broker::diff_instrument_masters(&r1.instruments, &r2.instruments);
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].lot_size_changed, Some((75, 65)));
    assert_eq!(
        diff.changed[0].tick_size_changed,
        Some(("0.05".parse().unwrap(), "0.10".parse().unwrap()))
    );

    let ledger = Ledger::open_in_memory(SecretString::new("audit-key"), None).unwrap();
    validate_and_save_instruments(
        &ledger,
        &r2,
        &InstrumentRefreshGuard::with_min_instruments(1),
    )
    .unwrap();
    assert!(om_broker::is_instrument_master_fresh(&ledger, fixed_now()).unwrap());
    assert!(
        !om_broker::is_instrument_master_fresh(&ledger, fixed_now() + Duration::days(1)).unwrap()
    );
}

#[test]
fn per_exchange_drop_duplicates_negative_tick_and_holidays_toml() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    // 1) Default guard rejects a 1-row first download!
    let one_row = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         408065,1594,INFY,INFOSYS,1500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    let ledger = Ledger::open_in_memory(SecretString::new("audit-key"), None).unwrap();
    assert!(
        validate_and_save_instruments(&ledger, &one_row, &InstrumentRefreshGuard::default(),)
            .is_err()
    );

    // 2) Losing every MCX row (40% overall drop: 20 -> 12) MUST be rejected by per-exchange guard!
    let mut csv_20 = String::from(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
    );
    for i in 1..=10u64 {
        csv_20.push_str(&format!("{i},{i},NSE{i},NSE{i},100,,0,0.05,1,EQ,NSE,NSE\n"));
    }
    for i in 101..=110u64 {
        csv_20.push_str(&format!(
            "{i},{i},MCX{i},MCX{i},100,2027-01-29,0,1.0,1,FUT,MCX-FUT,MCX\n"
        ));
    }
    let r20 = parse_kite_instruments_csv(&csv_20, today).unwrap();
    let guard_small = InstrumentRefreshGuard::with_min_instruments(5);
    validate_and_save_instruments(&ledger, &r20, &guard_small).unwrap();
    assert_eq!(ledger.load_instruments().unwrap().len(), 20);

    let mut csv_no_mcx = String::from(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
    );
    for i in 1..=12u64 {
        csv_no_mcx.push_str(&format!("{i},{i},NSE{i},NSE{i},100,,0,0.05,1,EQ,NSE,NSE\n"));
    }
    let r_no_mcx = parse_kite_instruments_csv(&csv_no_mcx, today).unwrap();
    let err = validate_and_save_instruments(&ledger, &r_no_mcx, &guard_small).unwrap_err();
    assert!(err.to_string().contains("MCX"), "got: {err}");
    assert_eq!(ledger.load_instruments().unwrap().len(), 20);

    // 3) Identical duplicate collapsed cleanly; conflicting duplicate QUARANTINED
    //    (removed from tradable `instruments` AND flagged in `conflicting_duplicates`)!
    let dup_csv = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0,0,EQ,INDICES,NSE\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0,0,EQ,INDICES,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,50,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,75,EQ,NSE,NSE\n";
    let dup_rep = parse_kite_instruments_csv(dup_csv, today).unwrap();
    assert_eq!(dup_rep.instruments.len(), 1);
    assert_eq!(dup_rep.instruments[0].instrument_token, 256265);
    assert_eq!(dup_rep.deduplicated_identical, 1);
    assert_eq!(dup_rep.conflicting_duplicates, vec![408065]);

    // 4) Negative-price packet skipped & counted without discarding good ticks in frame!
    let mut frame = Vec::new();
    frame.extend_from_slice(&3u16.to_be_bytes());
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&408065u32.to_be_bytes());
    frame.extend_from_slice(&150_000i32.to_be_bytes());
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&999u32.to_be_bytes());
    frame.extend_from_slice(&(-500i32).to_be_bytes());
    frame.extend_from_slice(&8u16.to_be_bytes());
    frame.extend_from_slice(&738561u32.to_be_bytes());
    frame.extend_from_slice(&250_000i32.to_be_bytes());

    let decoded = parse_kite_binary_frame(&frame, fixed_now()).unwrap();
    assert_eq!(decoded.ticks.len(), 2);
    assert_eq!(decoded.skipped_invalid_packets, 1);
    assert_eq!(decoded.ticks[0].instrument_token, 408065);
    assert_eq!(decoded.ticks[1].instrument_token, 738561);

    // 5) Load real config/holidays.toml cleanly!
    let cal =
        MarketCalendar::from_toml_str(include_str!("../../../../config/holidays.toml")).unwrap();
    let rep_day = DateTime::parse_from_rfc3339("2026-01-26T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let budget_day = DateTime::parse_from_rfc3339("2026-02-01T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert!(!is_within_market_hours_ist(Exchange::NSE, rep_day, &cal));
    assert!(is_within_market_hours_ist(Exchange::NSE, budget_day, &cal));
}

#[test]
fn index_duplicate_segment_keeps_indices_row_while_quarantining_trading_conflicts() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    // Case A: NSE-INDICES first, INDICES second (same trading fields) -> preserved with segment == "INDICES"!
    let csv_a = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0.05,1,EQ,NSE-INDICES,NSE\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0.05,1,EQ,INDICES,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,50,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,75,EQ,NSE,NSE\n";
    let rep_a = parse_kite_instruments_csv(csv_a, today).unwrap();
    assert_eq!(rep_a.instruments.len(), 1);
    assert_eq!(rep_a.instruments[0].instrument_token, 256265);
    assert_eq!(rep_a.instruments[0].segment, "INDICES");
    assert_eq!(rep_a.deduplicated_identical, 1);
    assert_eq!(rep_a.conflicting_duplicates, vec![408065]);

    // Case B: INDICES first, NSE-INDICES second -> still retains segment == "INDICES"!
    let csv_b = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0.05,1,EQ,INDICES,NSE\n\
256265,1001,NIFTY 50,NIFTY 50,24500,,0,0.05,1,EQ,NSE-INDICES,NSE\n";
    let rep_b = parse_kite_instruments_csv(csv_b, today).unwrap();
    assert_eq!(rep_b.instruments.len(), 1);
    assert_eq!(rep_b.instruments[0].segment, "INDICES");
    assert_eq!(rep_b.deduplicated_identical, 1);
    assert!(rep_b.conflicting_duplicates.is_empty());
}
