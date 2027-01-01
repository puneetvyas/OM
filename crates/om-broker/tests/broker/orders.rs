use super::*;

/// Zerodha kiteconnect-mocks style `orders.json` including an `MTF` order and a `REJECTED` order with `status_message`.
const ZERODHA_SAMPLE_ORDERS_JSON: &str = r#"{
  "status": "success",
  "data": [
    {
      "order_id": "261231000000001",
      "parent_order_id": null,
      "tag": "OME01J9X4K8M2P7Q3R9V",
      "exchange": "NSE",
      "tradingsymbol": "INFY",
      "transaction_type": "BUY",
      "product": "CNC",
      "order_type": "LIMIT",
      "quantity": 10,
      "filled_quantity": 10,
      "price": 1500.5,
      "status": "COMPLETE",
      "status_message": null,
      "order_timestamp": "2026-12-31 09:20:05"
    },
    {
      "order_id": "261231000000002",
      "parent_order_id": null,
      "tag": null,
      "exchange": "NSE",
      "tradingsymbol": "TCS",
      "transaction_type": "BUY",
      "product": "MTF",
      "order_type": "LIMIT",
      "quantity": 5,
      "filled_quantity": 0,
      "price": 3900,
      "status": "OPEN",
      "status_message": null,
      "order_timestamp": "2026-12-31 09:25:00"
    },
    {
      "order_id": "261231000000003",
      "parent_order_id": null,
      "tag": null,
      "exchange": "NSE",
      "tradingsymbol": "RELIANCE",
      "transaction_type": "BUY",
      "product": "MIS",
      "order_type": "LIMIT",
      "quantity": 50,
      "filled_quantity": 0,
      "price": 2500,
      "status": "REJECTED",
      "status_message": "RMS:Insufficient funds; Required:125000 Available:10000",
      "order_timestamp": "2026-12-31 09:30:00"
    }
  ]
}"#;

/// Zerodha kiteconnect-mocks style `positions.json` including a `CO` cover-order position.
const ZERODHA_SAMPLE_POSITIONS_JSON: &str = r#"{
  "status": "success",
  "data": {
    "net": [
      {
        "tradingsymbol": "INFY",
        "exchange": "NSE",
        "instrument_token": 408065,
        "product": "CNC",
        "quantity": 10,
        "overnight_quantity": 0,
        "average_price": 1500.5,
        "last_price": 1510.0,
        "realised": 0,
        "unrealised": 95.0,
        "pnl": 95.0
      },
      {
        "tradingsymbol": "SBIN",
        "exchange": "NSE",
        "instrument_token": 779521,
        "product": "CO",
        "quantity": 20,
        "overnight_quantity": 0,
        "average_price": 800.0,
        "last_price": 805.0,
        "realised": 0,
        "unrealised": 100.0,
        "pnl": 100.0
      }
    ],
    "day": []
  }
}"#;

#[test]
fn paper_mode_blocks_place_modify_cancel_on_both_adapters_with_zero_calls() {
    let store = InMemorySecretStore::default();
    let paper_session = signed_in_session(&store, TradingMode::Paper);
    let http = QueuedHttp::new(vec![]);
    let connect = KiteConnectAdapter::new(&http, paper_session).with_clock(fixed_now);

    let place = sample_place_req(OrderType::Limit, None);
    let modify = sample_modify_req(OrderType::Limit, None);
    let cancel = sample_cancel_req();

    assert_eq!(
        connect.place_order(&place).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(
        connect.modify_order(&modify).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(
        connect.cancel_order(&cancel).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(http.call_count(), 0);

    let cli_runner = QueuedCli::new(vec![]);
    let cli = KiteCliAdapter::new("test-account", TradingMode::Paper, &cli_runner);
    assert_eq!(
        cli.place_order(&place).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(
        cli.modify_order(&modify).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(
        cli.cancel_order(&cancel).unwrap_err(),
        BrokerError::PaperModeBlocksLiveOrder
    );
    assert_eq!(cli_runner.call_count(), 0);
}

#[test]
fn exhaustive_reply_matrix_for_kite_connect_place_modify_cancel() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Expect {
        Ok,
        Rejected,
        SessionExpired,
        RateLimited,
        Ambiguous,
    }

    let cases: Vec<(&str, Result<HttpResponse, HttpTransportError>, Expect)> = vec![
        (
            "200 success with order_id",
            Ok(HttpResponse {
                status: 200,
                body: br#"{"status":"success","data":{"order_id":"261231000100"}}"#.to_vec(),
            }),
            Expect::Ok,
        ),
        (
            "200 success missing data",
            Ok(HttpResponse {
                status: 200,
                body: br#"{"status":"success"}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "200 success missing order_id",
            Ok(HttpResponse {
                status: 200,
                body: br#"{"status":"success","data":{}}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "200 unrecognized JSON",
            Ok(HttpResponse {
                status: 200,
                body: br#"{"unexpected":"shape"}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "200 non-JSON HTML",
            Ok(HttpResponse {
                status: 200,
                body: b"<html>gateway</html>".to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "302 redirect",
            Ok(HttpResponse {
                status: 302,
                body: b"Found".to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "400 OrderException definite reject",
            Ok(HttpResponse {
                status: 400,
                body: br#"{"status":"error","error_type":"OrderException","message":"Insufficient funds"}"#.to_vec(),
            }),
            Expect::Rejected,
        ),
        (
            "403 PermissionException static IP (MUST NOT logout)",
            Ok(HttpResponse {
                status: 403,
                body: br#"{"status":"error","error_type":"PermissionException","message":"Static IP address not allowed"}"#.to_vec(),
            }),
            Expect::Rejected,
        ),
        (
            "403 TokenException (MUST logout)",
            Ok(HttpResponse {
                status: 403,
                body: br#"{"status":"error","error_type":"TokenException","message":"Invalid session"}"#.to_vec(),
            }),
            Expect::SessionExpired,
        ),
        (
            "400 DataException unclear (OMS reply unreadable)",
            Ok(HttpResponse {
                status: 400,
                body: br#"{"status":"error","error_type":"DataException","message":"Invalid OMS response"}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "400 GeneralException unclear",
            Ok(HttpResponse {
                status: 400,
                body: br#"{"status":"error","error_type":"GeneralException","message":"Internal error"}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "400 NetworkException unclear",
            Ok(HttpResponse {
                status: 400,
                body: br#"{"status":"error","error_type":"NetworkException","message":"OMS timeout"}"#.to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "408 request timeout",
            Ok(HttpResponse {
                status: 408,
                body: b"Timeout".to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "429 valid Kite JSON rate limit",
            Ok(HttpResponse {
                status: 429,
                body: br#"{"status":"error","error_type":"TooManyRequests","message":"Too many requests"}"#.to_vec(),
            }),
            Expect::RateLimited,
        ),
        (
            "429 bare non-JSON",
            Ok(HttpResponse {
                status: 429,
                body: b"rate limited".to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "502 bad gateway",
            Ok(HttpResponse {
                status: 502,
                body: b"Bad Gateway".to_vec(),
            }),
            Expect::Ambiguous,
        ),
        (
            "Transport timeout",
            Err(HttpTransportError::Timeout("timed out".into())),
            Expect::Ambiguous,
        ),
    ];

    for (label, resp, expected) in cases {
        for op in ["place", "modify", "cancel"] {
            let store = InMemorySecretStore::default();
            let session = signed_in_session(&store, TradingMode::Live);
            let http = QueuedHttp::new(vec![resp.clone()]);
            let adapter = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);

            let res: Result<(), BrokerError> = match op {
                "place" => adapter
                    .place_order(&sample_place_req(OrderType::Limit, None))
                    .map(|_| ()),
                "modify" => adapter
                    .modify_order(&sample_modify_req(OrderType::Limit, None))
                    .map(|_| ()),
                "cancel" => adapter.cancel_order(&sample_cancel_req()).map(|_| ()),
                _ => unreachable!(),
            };

            let actual = match &res {
                Ok(()) => Expect::Ok,
                Err(BrokerError::Rejected { .. }) => Expect::Rejected,
                Err(BrokerError::SessionExpired(_)) => Expect::SessionExpired,
                Err(BrokerError::RateLimited(_)) => Expect::RateLimited,
                Err(BrokerError::AmbiguousNetwork(_)) => Expect::Ambiguous,
                Err(other) => panic!("case '{label}' ({op}) got unexpected error: {other:?}"),
            };
            assert_eq!(actual, expected, "KiteConnect case '{label}' op={op}");

            // PermissionException leaves session SignedIn; TokenException marks SignedOutElsewhere!
            if label.contains("PermissionException") {
                assert_eq!(
                    adapter.session_info(fixed_now()).state,
                    SessionState::SignedIn
                );
                if let Err(BrokerError::Rejected { plain_reason, .. }) = res {
                    assert!(plain_reason.contains("static IP"));
                }
            }
            if label.contains("TokenException") {
                assert_eq!(
                    adapter.session_info(fixed_now()).state,
                    SessionState::SignedOutElsewhere
                );
            }
        }
    }
}

#[test]
fn exhaustive_reply_matrix_for_kite_cli_place_modify_cancel() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Expect {
        Ok,
        Rejected,
        SessionExpired,
        RateLimited,
        InvalidInput,
        Ambiguous,
    }

    let cases: Vec<(&str, Result<CommandOutput, String>, Expect)> = vec![
        (
            "exit 0 valid JSON order_id",
            Ok(CommandOutput {
                exit_code: 0,
                stdout: r#"{"order_id":"261231000100"}"#.into(),
                stderr: String::new(),
            }),
            Expect::Ok,
        ),
        (
            "exit 0 non-JSON output",
            Ok(CommandOutput {
                exit_code: 0,
                stdout: "Order placed maybe".into(),
                stderr: String::new(),
            }),
            Expect::Ambiguous,
        ),
        (
            "exit 1 TimeoutError",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"TimeoutError","message":"deadline"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::Ambiguous,
        ),
        (
            "exit 1 DataException unclear",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"DataException","message":"bad oms reply"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::Ambiguous,
        ),
        (
            "exit 1 GeneralException",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"GeneralException","message":"unknown"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::Ambiguous,
        ),
        (
            "exit 1 CloudflareBlocked",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"CloudflareBlocked","message":"blocked"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::Ambiguous,
        ),
        (
            "exit 1 OrderException",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"OrderException","message":"Insufficient funds"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::Rejected,
        ),
        (
            "exit 1 MissingSession",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"MissingSession","message":"login required"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::SessionExpired,
        ),
        (
            "exit 1 TooManyRequests",
            Ok(CommandOutput {
                exit_code: 1,
                stdout: r#"{"ok":false,"error":{"type":"TooManyRequests","message":"slow down"}}"#.into(),
                stderr: String::new(),
            }),
            Expect::RateLimited,
        ),
        (
            "exit 2 usage error",
            Ok(CommandOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "unknown flag".into(),
            }),
            Expect::InvalidInput,
        ),
        (
            "runner timeout",
            Err("command timed out".into()),
            Expect::Ambiguous,
        ),
    ];

    for (label, out, expected) in cases {
        for op in ["place", "modify", "cancel"] {
            let profile_ok = Ok(CommandOutput {
                exit_code: 0,
                stdout: r#"{"user_id":"AB1234"}"#.into(),
                stderr: String::new(),
            });
            let runner = QueuedCli::new(vec![profile_ok, out.clone()]);
            let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &runner)
                .with_expected_user_id("AB1234");

            let res: Result<(), BrokerError> = match op {
                "place" => cli
                    .place_order(&sample_place_req(OrderType::Limit, None))
                    .map(|_| ()),
                "modify" => cli
                    .modify_order(&sample_modify_req(OrderType::Limit, None))
                    .map(|_| ()),
                "cancel" => cli.cancel_order(&sample_cancel_req()).map(|_| ()),
                _ => unreachable!(),
            };

            let actual = match &res {
                Ok(()) => Expect::Ok,
                Err(BrokerError::Rejected { .. }) => Expect::Rejected,
                Err(BrokerError::SessionExpired(_)) => Expect::SessionExpired,
                Err(BrokerError::RateLimited(_)) => Expect::RateLimited,
                Err(BrokerError::InvalidInput(_)) => Expect::InvalidInput,
                Err(BrokerError::AmbiguousNetwork(_)) => Expect::Ambiguous,
                Err(other) => panic!("CLI case '{label}' ({op}) unexpected: {other:?}"),
            };
            assert_eq!(actual, expected, "KiteCli case '{label}' op={op}");
        }
    }
}

#[test]
fn zerodha_samples_preserve_good_rows_surface_mtf_co_and_reject_missing_fields() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Paper);
    let http = QueuedHttp::new(vec![
        Ok(HttpResponse {
            status: 200,
            body: ZERODHA_SAMPLE_ORDERS_JSON.as_bytes().to_vec(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: ZERODHA_SAMPLE_POSITIONS_JSON.as_bytes().to_vec(),
        }),
        // Missing 'net' array in positions MUST fail!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"day":[]}}"#.to_vec(),
        }),
        // Missing position 'quantity' MUST fail!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"net":[{"tradingsymbol":"INFY","exchange":"NSE","instrument_token":408065,"product":"CNC","average_price":1500,"last_price":1505,"pnl":50}],"day":[]}}"#.to_vec(),
        }),
        // Missing margins 'equity' MUST fail!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{}}"#.to_vec(),
        }),
        // Missing trade 'average_price' MUST fail!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[{"order_id":"O1","trade_id":"T1","exchange":"NSE","tradingsymbol":"INFY","transaction_type":"BUY","product":"CNC","quantity":10}]}"#.to_vec(),
        }),
    ]);
    let adapter = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);

    // 1) Orders: 2 supported (INFY Complete + RELIANCE Rejected with status_message) + 1 unsupported (TCS MTF)!
    let orders = adapter.fetch_orders().unwrap();
    assert_eq!(orders.items.len(), 2);
    assert_eq!(orders.unsupported.len(), 1);
    assert_eq!(
        orders.unsupported[0].identifier.as_deref(),
        Some("261231000000002")
    );
    assert!(orders.unsupported[0].reason.contains("MTF"));
    assert_eq!(orders.items[1].status, BrokerOrderStatus::Rejected);
    assert_eq!(
        orders.items[1].status_message.as_deref(),
        Some("RMS:Insufficient funds; Required:125000 Available:10000")
    );

    // 2) Positions: 1 supported (INFY CNC) + 1 unsupported (SBIN CO)!
    let pos = adapter.fetch_positions(fixed_now()).unwrap();
    assert_eq!(pos.positions.net.len(), 1);
    assert_eq!(pos.positions.net[0].tradingsymbol, "INFY");
    assert_eq!(pos.unsupported.len(), 1);
    assert!(pos.unsupported[0].reason.contains("CO"));

    // 3) Missing required fields all return Parse errors (never silent zeros or flat book)!
    assert!(matches!(
        adapter.fetch_positions(fixed_now()),
        Err(BrokerError::Parse(_))
    ));
    assert!(matches!(
        adapter.fetch_positions(fixed_now()),
        Err(BrokerError::Parse(_))
    ));
    assert!(matches!(
        adapter.fetch_margins(fixed_now()),
        Err(BrokerError::Parse(_))
    ));
    assert!(matches!(adapter.fetch_trades(), Err(BrokerError::Parse(_))));
}

#[test]
fn market_protection_required_on_market_and_slm_for_place_and_modify() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Live);
    let ok_http = || {
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"order_id":"261231000100"}}"#.to_vec(),
        })
    };
    let http = QueuedHttp::new(vec![ok_http(), ok_http()]);
    let connect = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);

    // SL-M place without market_protection -> InvalidInput
    assert!(matches!(
        connect.place_order(&sample_place_req(OrderType::StopLossMarket, None)),
        Err(BrokerError::InvalidInput(_))
    ));
    // Modify to Market or SL-M without market_protection -> InvalidInput
    assert!(matches!(
        connect.modify_order(&sample_modify_req(OrderType::Market, None)),
        Err(BrokerError::InvalidInput(_))
    ));
    assert!(matches!(
        connect.modify_order(&sample_modify_req(OrderType::StopLossMarket, None)),
        Err(BrokerError::InvalidInput(_))
    ));
    assert_eq!(http.call_count(), 0);

    // SL-M place WITH Auto + modify to Market WITH 2% -> both send market_protection!
    connect
        .place_order(&sample_place_req(
            OrderType::StopLossMarket,
            Some(MarketProtection::Auto),
        ))
        .unwrap();
    connect
        .modify_order(&sample_modify_req(
            OrderType::Market,
            Some(MarketProtection::Percent(Decimal::from(2))),
        ))
        .unwrap();
    let reqs = http.requests.lock().unwrap().clone();
    assert!(reqs[0]
        .form_body
        .contains(&("market_protection".into(), "-1".into())));
    assert!(reqs[1]
        .form_body
        .contains(&("market_protection".into(), "2".into())));

    // Same guard on KiteCliAdapter!
    let cli_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"order_id":"261231000100"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &cli_runner)
        .with_expected_user_id("AB1234");
    assert!(matches!(
        cli.place_order(&sample_place_req(OrderType::StopLossMarket, None)),
        Err(BrokerError::InvalidInput(_))
    ));
    assert!(matches!(
        cli.modify_order(&sample_modify_req(OrderType::Market, None)),
        Err(BrokerError::InvalidInput(_))
    ));
    assert_eq!(cli_runner.call_count(), 0);
    cli.modify_order(&sample_modify_req(
        OrderType::StopLossMarket,
        Some(MarketProtection::Auto),
    ))
    .unwrap();
    let cli_args = cli_runner.calls.lock().unwrap()[1].clone();
    assert!(cli_args.contains(&"--market-protection".to_string()));
}

#[test]
fn kite_connect_estimate_margin_parses_exact_decimal_and_fails_closed() {
    use om_broker::MarginQuery;

    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Live);
    let http = QueuedHttp::new(vec![
        // 1) Valid Kite Connect v3 POST /margins/orders reply with UNQUOTED 22-digit total
        //    (beyond IEEE-754 f64 precision) and a nested `charges.total` that must be skipped.
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[{"type":"equity","tradingsymbol":"INFY","exchange":"NSE","span":0,"exposure":0,"option_premium":0,"additional":0,"bo":0,"cash":0,"var":3000.5,"pnl":{"realised":0,"unrealised":0},"leverage":5,"charges":{"total":12.34},"total":123456789012345678.1234}]}"#.to_vec(),
        }),
        // 2) Negative margin fails closed -> None
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[{"total":-50.0}]}"#.to_vec(),
        }),
        // 3) Empty data array fails closed -> None
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[]}"#.to_vec(),
        }),
        // 4) Server error fails closed -> None
        Ok(HttpResponse {
            status: 503,
            body: b"unavailable".to_vec(),
        }),
        // 5) Duplicate `total` key fails closed (`X3-1`) -> None
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[{"total":100,"total":99999}]}"#.to_vec(),
        }),
        // 6) Duplicate `data` key fails closed (`X3-1`) -> None
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[{"total":100}],"data":[{"total":99999}]}"#
                .to_vec(),
        }),
    ]);
    let adapter = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);
    let query = MarginQuery {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY",
        side: Side::Buy,
        product: Product::MIS,
        quantity: 10,
        // Beyond IEEE-754 binary64 exact precision (18 significant digits).
        reference_price: Price::from_str_exact("123456789012345.125").unwrap(),
    };

    assert_eq!(
        adapter.estimate_margin(&query),
        Some(Money::from_str_exact("123456789012345678.1234").unwrap())
    );
    let reqs = http.requests.lock().unwrap();
    assert_eq!(reqs[0].url, "https://api.kite.trade/margins/orders");
    let body = reqs[0].json_body.as_deref().unwrap();
    assert!(
        body.contains("\"price\":123456789012345.125"),
        "price must preserve exact decimal precision without f64: {body}"
    );
    assert!(body.contains("\"tradingsymbol\":\"INFY\""), "body: {body}");
    drop(reqs);

    assert_eq!(adapter.estimate_margin(&query), None);
    assert_eq!(adapter.estimate_margin(&query), None);
    assert_eq!(adapter.estimate_margin(&query), None);
    // Duplicate `total` and duplicate `data` keys MUST fail closed (`X3-1`).
    assert_eq!(adapter.estimate_margin(&query), None);
    assert_eq!(adapter.estimate_margin(&query), None);

    // Zero quantity returns None without hitting transport.
    let zero_q = MarginQuery {
        quantity: 0,
        ..query
    };
    assert_eq!(adapter.estimate_margin(&zero_q), None);
}

#[test]
fn curl_globoff_and_broker_order_id_validation_blocks_ranges_and_traversal() {
    // 1) CurlHttpTransport stdin config includes `globoff` so `[...]` / `{...}` can never expand!
    let curl = CurlHttpTransport::default();
    let cfg = curl.build_curl_stdin_config(&HttpRequest {
        method: HttpMethod::Delete,
        url: "https://api.kite.trade/orders/regular/261231000100".into(),
        headers: Vec::new(),
        form_body: Vec::new(),
        json_body: None,
    });
    assert!(
        cfg.contains("globoff\n"),
        "curl config missing globoff: {cfg}"
    );

    // 2) Both KiteConnectAdapter and KiteCliAdapter reject any non-alphanumeric broker_order_id
    //    with InvalidInput and ZERO transport/CLI calls!
    let store = InMemorySecretStore::default();
    let http = QueuedHttp::new(vec![]);
    let session = signed_in_session(&store, TradingMode::Live);
    let rest = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);
    let cli_runner = QueuedCli::new(vec![]);
    let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &cli_runner);

    for bad_id in [
        "[1001-1003]",
        "{1001,1002}",
        "../orders",
        "1001?variety=amo",
        "1001 1002",
        "B-100",
        "--help",
        "",
    ] {
        let mut mreq = sample_modify_req(OrderType::Limit, None);
        mreq.broker_order_id = bad_id.to_string();
        assert!(
            matches!(rest.modify_order(&mreq), Err(BrokerError::InvalidInput(_))),
            "REST modify must reject bad_id={bad_id:?}"
        );
        assert!(
            matches!(cli.modify_order(&mreq), Err(BrokerError::InvalidInput(_))),
            "CLI modify must reject bad_id={bad_id:?}"
        );

        let mut creq = sample_cancel_req();
        creq.broker_order_id = bad_id.to_string();
        assert!(
            matches!(rest.cancel_order(&creq), Err(BrokerError::InvalidInput(_))),
            "REST cancel must reject bad_id={bad_id:?}"
        );
        assert!(
            matches!(cli.cancel_order(&creq), Err(BrokerError::InvalidInput(_))),
            "CLI cancel must reject bad_id={bad_id:?}"
        );
    }
    assert_eq!(http.call_count(), 0);
    assert_eq!(cli_runner.calls.lock().unwrap().len(), 0);
}

#[test]
fn order_ack_validates_format_and_matching_id_on_both_adapters() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Live);

    // 1) Malformed ack IDs on place/modify/cancel MUST route to AmbiguousNetwork (exit 7)!
    for bad_ack_id in ["../evil", "[1001-1003]", "B-100", "123 456"] {
        let http = QueuedHttp::new(vec![
            Ok(HttpResponse {
                status: 200,
                body: format!(r#"{{"status":"success","data":{{"order_id":"{bad_ack_id}"}}}}"#)
                    .into_bytes(),
            }),
            Ok(HttpResponse {
                status: 200,
                body: format!(r#"{{"status":"success","data":{{"order_id":"{bad_ack_id}"}}}}"#)
                    .into_bytes(),
            }),
            Ok(HttpResponse {
                status: 200,
                body: format!(r#"{{"status":"success","data":{{"order_id":"{bad_ack_id}"}}}}"#)
                    .into_bytes(),
            }),
        ]);
        let rest = KiteConnectAdapter::new(&http, session_copy(&store)).with_clock(fixed_now);
        assert!(matches!(
            rest.place_order(&sample_place_req(OrderType::Limit, None)),
            Err(BrokerError::AmbiguousNetwork(_))
        ));
        assert!(matches!(
            rest.modify_order(&sample_modify_req(OrderType::Limit, None)),
            Err(BrokerError::AmbiguousNetwork(_))
        ));
        assert!(matches!(
            rest.cancel_order(&sample_cancel_req()),
            Err(BrokerError::AmbiguousNetwork(_))
        ));

        let profile_ok = || {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: r#"{"user_id":"AB1234"}"#.into(),
                stderr: String::new(),
            })
        };
        let bad_cli_out = || {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(r#"{{"order_id":"{bad_ack_id}"}}"#),
                stderr: String::new(),
            })
        };
        let cli_runner = QueuedCli::new(vec![
            profile_ok(),
            bad_cli_out(),
            profile_ok(),
            bad_cli_out(),
            profile_ok(),
            bad_cli_out(),
        ]);
        let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &cli_runner)
            .with_expected_user_id("AB1234");
        assert!(matches!(
            cli.place_order(&sample_place_req(OrderType::Limit, None)),
            Err(BrokerError::AmbiguousNetwork(_))
        ));
        assert!(matches!(
            cli.modify_order(&sample_modify_req(OrderType::Limit, None)),
            Err(BrokerError::AmbiguousNetwork(_))
        ));
        assert!(matches!(
            cli.cancel_order(&sample_cancel_req()),
            Err(BrokerError::AmbiguousNetwork(_))
        ));
    }

    // 2) Mismatched ack ID on modify/cancel (requested 261231000100, got 261231999999)
    //    MUST route to AmbiguousNetwork on BOTH adapters!
    let http_mismatch = QueuedHttp::new(vec![
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"order_id":"261231999999"}}"#.to_vec(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"order_id":"261231999999"}}"#.to_vec(),
        }),
    ]);
    let rest_mm = KiteConnectAdapter::new(&http_mismatch, session).with_clock(fixed_now);
    assert!(matches!(
        rest_mm.modify_order(&sample_modify_req(OrderType::Limit, None)),
        Err(BrokerError::AmbiguousNetwork(ref msg)) if msg.contains("does not match")
    ));
    assert!(matches!(
        rest_mm.cancel_order(&sample_cancel_req()),
        Err(BrokerError::AmbiguousNetwork(ref msg)) if msg.contains("does not match")
    ));

    let cli_mm_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"order_id":"261231999999"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"order_id":"261231999999"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_mm = KiteCliAdapter::new("test-account", TradingMode::Live, &cli_mm_runner)
        .with_expected_user_id("AB1234");
    assert!(matches!(
        cli_mm.modify_order(&sample_modify_req(OrderType::Limit, None)),
        Err(BrokerError::AmbiguousNetwork(ref msg)) if msg.contains("does not match")
    ));
    assert!(matches!(
        cli_mm.cancel_order(&sample_cancel_req()),
        Err(BrokerError::AmbiguousNetwork(ref msg)) if msg.contains("does not match")
    ));
}
