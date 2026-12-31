use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use om_broker::{
    encode_sntp_server_reply, fetch_egress_ip, is_us_dst_date, is_within_market_hours_ist,
    load_instruments_from_sqlite, parse_kite_binary_frame, parse_kite_instruments_csv,
    parse_kite_ws_text_postback, run_premarket_checks, save_instruments_to_sqlite,
    search_instruments, validate_and_save_instruments_to_sqlite, BrokerAdapter, BrokerAdapterKind,
    BrokerError, CancelOrderRequest, CheckStatus, CommandOutput, CommandRunner, CurlHttpTransport,
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
    InstrumentRefreshGuard, InstrumentSearchQuery, KiteCliAdapter, KiteConnectAdapter,
    KiteSessionManager, LedgerPolicyBlockRecorder, MarginsSnapshot, MarketCalendar,
    ModifyOrderRequest, OAuthCallbackListener, PlaceOrderRequest, PreMarketInputs,
    PreMarketVerdict, SegmentMargin, SessionInfo, SessionState, SntpClockClient, StalenessTracker,
    SubscriptionAllocator, SubscriptionPriority, SystemCommandRunner, TickFreshness, TickMode,
    WsPostbackBuffer, WsTextPostback,
};
use om_domain::{
    ClientTag, Exchange, KiteBrokerStatus, MarketProtection, Money, OmConfig, Order, OrderRole,
    OrderSource, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_storage::{AccountRecord, InMemoryAuditAnchor, InMemorySecretStore, Ledger, SecretString};
use rusqlite::Connection;
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::Mutex;
use std::time::Duration as StdDuration;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Shared test helpers & Zerodha official sample fixtures
// ---------------------------------------------------------------------------

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-31T10:15:00+05:30")
        .unwrap()
        .with_timezone(&Utc)
}

struct QueuedHttp {
    responses: Mutex<VecDeque<Result<HttpResponse, HttpTransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl QueuedHttp {
    fn new(items: Vec<Result<HttpResponse, HttpTransportError>>) -> Self {
        Self {
            responses: Mutex::new(items.into()),
            requests: Mutex::new(Vec::new()),
        }
    }
    fn call_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl HttpTransport for QueuedHttp {
    fn execute(&self, req: &HttpRequest) -> Result<HttpResponse, HttpTransportError> {
        self.requests.lock().unwrap().push(req.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("queued HTTP response")
    }
}

struct QueuedCli {
    outputs: Mutex<VecDeque<Result<CommandOutput, String>>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl QueuedCli {
    fn new(items: Vec<Result<CommandOutput, String>>) -> Self {
        Self {
            outputs: Mutex::new(items.into()),
            calls: Mutex::new(Vec::new()),
        }
    }
    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl CommandRunner for QueuedCli {
    fn run(&self, _program: &str, args: &[String]) -> Result<CommandOutput, String> {
        self.calls.lock().unwrap().push(args.to_vec());
        self.outputs
            .lock()
            .unwrap()
            .pop_front()
            .expect("queued CLI output")
    }
}

fn signed_in_session<'a>(
    store: &'a InMemorySecretStore,
    mode: TradingMode,
) -> KiteSessionManager<'a> {
    let mut mgr = KiteSessionManager::new("puneet-main", mode, "06:00", store)
        .unwrap()
        .with_expected_user_id("AB1234");
    mgr.store_app_credentials(&SecretString::new("k1"), &SecretString::new("s1"))
        .unwrap();
    let t = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: serde_json::json!({
            "status": "success",
            "data": {"user_id": "AB1234", "access_token": "tok_live_1"}
        })
        .to_string()
        .into_bytes(),
    })]);
    mgr.exchange_request_token(&t, "req_1", fixed_now())
        .unwrap();
    mgr
}

fn sample_place_req(order_type: OrderType, mp: Option<MarketProtection>) -> PlaceOrderRequest {
    PlaceOrderRequest {
        internal_id: Uuid::now_v7(),
        client_tag: ClientTag::generate(OrderRole::Entry),
        source: OrderSource::Cli,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Buy,
        product: Product::CNC,
        order_type,
        validity: Validity::Day,
        quantity: 10,
        price: matches!(order_type, OrderType::Limit | OrderType::StopLossLimit)
            .then(|| Price::from_str_exact("1500.00").unwrap()),
        trigger_price: matches!(
            order_type,
            OrderType::StopLossLimit | OrderType::StopLossMarket
        )
        .then(|| Price::from_str_exact("1495.00").unwrap()),
        market_protection: mp,
        confirm: true,
    }
}

fn sample_modify_req(order_type: OrderType, mp: Option<MarketProtection>) -> ModifyOrderRequest {
    ModifyOrderRequest {
        internal_id: Some(Uuid::now_v7()),
        broker_order_id: "B-100".into(),
        source: OrderSource::Cli,
        order_type,
        validity: Validity::Day,
        quantity: 10,
        price: matches!(order_type, OrderType::Limit | OrderType::StopLossLimit)
            .then(|| Price::from_str_exact("1505.00").unwrap()),
        trigger_price: matches!(
            order_type,
            OrderType::StopLossLimit | OrderType::StopLossMarket
        )
        .then(|| Price::from_str_exact("1496.00").unwrap()),
        market_protection: mp,
        confirm: true,
    }
}

fn sample_cancel_req() -> CancelOrderRequest {
    CancelOrderRequest {
        internal_id: Some(Uuid::now_v7()),
        broker_order_id: "B-100".into(),
        source: OrderSource::Cli,
        confirm: true,
    }
}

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

// ---------------------------------------------------------------------------
// MF-1: Paper mode refuses real orders on BOTH KiteConnectAdapter & KiteCliAdapter
// ---------------------------------------------------------------------------

#[test]
fn mf1_paper_mode_blocks_place_modify_cancel_on_both_adapters_with_zero_calls() {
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
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &cli_runner);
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

// ---------------------------------------------------------------------------
// MF-2 + MF-4 + SF-O2: Exhaustive reply-type table test across place/modify/cancel
// ---------------------------------------------------------------------------

#[test]
fn mf2_exhaustive_reply_matrix_for_kite_connect_place_modify_cancel() {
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
                body: br#"{"status":"success","data":{"order_id":"B-OK"}}"#.to_vec(),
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

            // Verify MF-4: PermissionException leaves session SignedIn; TokenException marks SignedOutElsewhere!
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
fn mf2_exhaustive_reply_matrix_for_kite_cli_place_modify_cancel() {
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
                stdout: r#"{"order_id":"CLI-1"}"#.into(),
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
            let runner = QueuedCli::new(vec![out.clone()]);
            let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &runner);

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

// ---------------------------------------------------------------------------
// MF-3 + MF-7: Zerodha official sample fixtures (MTF order, CO position, status_message, required fields)
// ---------------------------------------------------------------------------

#[test]
fn mf3_and_mf7_zerodha_samples_preserve_good_rows_surface_mtf_co_and_reject_missing_fields() {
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
    assert_eq!(orders.items[1].status, KiteBrokerStatus::Rejected);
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

// ---------------------------------------------------------------------------
// MF-5: Market protection enforced on Market & SL-M for BOTH place & modify (REST & CLI)
// ---------------------------------------------------------------------------

#[test]
fn mf5_market_protection_required_on_market_and_slm_for_place_and_modify() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Live);
    let ok_http = || {
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"order_id":"B-MP"}}"#.to_vec(),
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
    let cli_runner = QueuedCli::new(vec![Ok(CommandOutput {
        exit_code: 0,
        stdout: r#"{"order_id":"CLI-MP"}"#.into(),
        stderr: String::new(),
    })]);
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_runner);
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
    let cli_args = cli_runner.calls.lock().unwrap()[0].clone();
    assert!(cli_args.contains(&"--market-protection".to_string()));
}

// ---------------------------------------------------------------------------
// SF-S2: In-place re-login on KiteConnectAdapter after TokenException
// ---------------------------------------------------------------------------

#[test]
fn sf_s2_adapter_can_relogin_in_place_after_403_token_exception() {
    let store = InMemorySecretStore::default();
    let session = signed_in_session(&store, TradingMode::Paper);
    let http = QueuedHttp::new(vec![
        // 1) TokenException triggers SignedOutElsewhere
        Ok(HttpResponse {
            status: 403,
            body: br#"{"status":"error","error_type":"TokenException","message":"expired"}"#
                .to_vec(),
        }),
        // 2) Re-login succeeds
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_new"}}"#
                .to_vec(),
        }),
        // 3) Next read works on the SAME adapter instance!
        Ok(HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":[]}"#.to_vec(),
        }),
    ]);
    let adapter = KiteConnectAdapter::new(&http, session).with_clock(fixed_now);
    assert!(matches!(
        adapter.fetch_orders(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(
        adapter.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );

    let info = adapter
        .relogin_with_request_token("req_fresh", fixed_now())
        .unwrap();
    assert_eq!(info.state, SessionState::SignedIn);
    assert!(adapter.fetch_orders().unwrap().items.is_empty());
}

// ---------------------------------------------------------------------------
// MF-6 + SF-I1 + SF-I2: Instrument guards, INDICES 0-tick/lot, and CE != RELIANCE
// ---------------------------------------------------------------------------

#[test]
fn mf6_and_sf_i1_i2_empty_drop_malformed_guards_indices_and_exact_option_type_search() {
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

    // SF-I2: Searching option_type="CE" returns ONLY NIFTY27JAN25500CE, NEVER RELIANCE!
    let ce_hits = search_instruments(
        &parsed.instruments,
        &InstrumentSearchQuery {
            option_type: Some("CE".into()),
            ..Default::default()
        },
    );
    assert_eq!(ce_hits.len(), 1);
    assert_eq!(ce_hits[0].tradingsymbol, "NIFTY27JAN25500CE");

    // Save 10 instruments to SQLite to test MF-6 guards.
    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&conn).unwrap();
    let mut ten = parsed.instruments.clone();
    for i in 0..5u64 {
        let mut extra = parsed.instruments[1].clone();
        extra.instrument_token = 900_000 + i;
        extra.tradingsymbol = format!("STOCK{i}");
        ten.push(extra);
    }
    save_instruments_to_sqlite(&mut conn, &ten).unwrap();
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 1) Header-only CSV MUST NOT wipe existing rows!
    let header_only = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(
        &mut conn,
        &header_only,
        &InstrumentRefreshGuard::default(),
    )
    .is_err());
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 2) >50% row-count drop (10 -> 2) MUST NOT wipe existing rows!
    let shrunk = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         408065,1594,INFY,INFOSYS,1500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(
        &mut conn,
        &shrunk,
        &InstrumentRefreshGuard::default(),
    )
    .is_err());
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 3) High malformed ratio (>5%) MUST NOT wipe existing rows!
    let high_bad = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         BADTOK,2885,BROKEN,BROKEN,2500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(
        &mut conn,
        &high_bad,
        &InstrumentRefreshGuard::default(),
    )
    .is_err());
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);
}

// ---------------------------------------------------------------------------
// SF-P1 + SF-P2: Pre-market checks (mode mismatch, stale/zero margins, unverifiable Live clock)
// ---------------------------------------------------------------------------

#[test]
fn sf_p1_and_p2_premarket_blocks_mode_mismatch_stale_zero_margins_and_unverifiable_live_clock() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    let paper_session = SessionInfo {
        account_id: "puneet-main".into(),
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
        reference_clock_utc: Some(now),
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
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

    // Unverifiable clock in Live mode MUST halt automation (SF-P2)!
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
        reference_clock_utc: None,
        instrument_master_valid_date: Some(today),
        instrument_diff: None,
        feed_healthy: true,
        margins: Ok(&fresh_live_margins),
    });
    assert_eq!(r2.verdict, PreMarketVerdict::HaltAutomation);
    assert!(r2.halt_automation);
}

// ---------------------------------------------------------------------------
// SF-M1..M4: Unknown WS packet skip, never-ticked immediate stale, MCX DST, holidays & weekends
// ---------------------------------------------------------------------------

#[test]
fn sf_m1_to_m4_ws_skip_unknown_packet_never_ticked_stale_mcx_dst_and_calendar() {
    let now = fixed_now();

    // SF-M1: Frame with 1 valid 8B LTP, 1 unknown 16B packet, and 1 valid 8B LTP -> keeps both valid ticks!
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

    // SF-M2: Registered token that has NEVER ticked is immediately NoTickReceived & stale during market hours!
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
    tracker.register_token(408065, Exchange::NSE);
    assert_eq!(
        tracker.freshness(408065, now),
        TickFreshness::NoTickReceived
    );
    assert!(tracker.is_stale(408065, now));

    // SF-M3: MCX US-DST seasonal close (23:55 IST in winter Dec 31, 23:30 IST in summer Jul 15)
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

    // SF-M4: Holiday is closed; special weekend session is open & enforces staleness!
    let rep_day_11am = DateTime::parse_from_rfc3339("2026-01-26T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        tracker.freshness(408065, rep_day_11am),
        TickFreshness::MarketClosed
    );
    let budget_11am = DateTime::parse_from_rfc3339("2026-02-01T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        tracker.freshness(408065, budget_11am),
        TickFreshness::NoTickReceived
    );
    assert!(tracker.is_stale(408065, budget_11am));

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

// ---------------------------------------------------------------------------
// SF-O1 + SF-O3 + SF-O4: CLI dry-run ack, ACT-12 SQLite audit record, and runner timeout
// ---------------------------------------------------------------------------

#[test]
fn sf_o1_o3_o4_cli_dry_run_act12_ledger_record_and_subprocess_timeout() {
    let now = fixed_now();

    // SF-O1: CLI modify/cancel preview returns dry_run=true (distinct from real execution)
    let cli_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true,"method":"PUT","path":"/orders/regular/B-100"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true,"method":"DELETE","path":"/orders/regular/B-100"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_runner);
    let mut mod_req = sample_modify_req(OrderType::Limit, None);
    mod_req.confirm = false;
    let mod_ack = cli.modify_order(&mod_req).unwrap();
    assert!(mod_ack.dry_run);
    let mut can_req = sample_cancel_req();
    can_req.confirm = false;
    let can_ack = cli.cancel_order(&can_req).unwrap();
    assert!(can_ack.dry_run);

    // SF-O3: ACT-12 block records a BLOCK row in SQLite risk_decisions + HMAC audit_log!
    let mut ledger = Ledger::open_in_memory(
        SecretString::new("audit-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: "puneet-main".into(),
            label: "Primary".into(),
            color_hex: "#38bdf8".into(),
            mode_default: TradingMode::Live,
            bod_capital: Money::from_str_exact("500000").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();
    let mut draft = Order::new_draft(
        "puneet-main",
        TradingMode::Live,
        OrderSource::Strategy {
            strategy_id: "orb".into(),
            version: "1.0".into(),
            signal: "s1".into(),
        },
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        10,
        Some(Price::from_str_exact("1500").unwrap()),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut draft, None, "Draft", "{}", now)
        .unwrap();

    let shared_ledger = Mutex::new(ledger);
    let recorder = LedgerPolicyBlockRecorder::new(&shared_ledger);
    let empty_runner = QueuedCli::new(vec![]);
    let cli_audited = KiteCliAdapter::new("puneet-main", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&recorder)
        .with_clock(fixed_now);

    let mut strat_req = sample_place_req(OrderType::Limit, None);
    strat_req.internal_id = draft.internal_id;
    strat_req.source = draft.source.clone();
    assert!(matches!(
        cli_audited.place_order(&strat_req),
        Err(BrokerError::AutomatedOrderBlockedOnKiteCli { .. })
    ));
    assert_eq!(empty_runner.call_count(), 0);
    {
        let mut guard = shared_ledger.lock().unwrap();
        let (result, rules): (String, String) = guard
            .connection()
            .query_row(
                "SELECT result, rules_json FROM risk_decisions WHERE internal_id = ?1",
                [draft.internal_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(result, "BLOCK");
        assert!(rules.contains("ACT-12"));
        assert!(guard.verify_audit_chain().is_ok());
    }

    // SF-O4: SystemCommandRunner enforces timeout on a hung process!
    let fast_timeout = SystemCommandRunner::with_timeout(StdDuration::from_millis(100));
    let err = fast_timeout
        .run("/bin/sleep", &["5".to_string()])
        .unwrap_err();
    assert!(err.contains("timed out"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Baseline regression tests: 184B Full 5-level depth + CDS scale + daily instrument diff/freshness
// ---------------------------------------------------------------------------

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

    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&conn).unwrap();
    save_instruments_to_sqlite(&mut conn, &r2.instruments).unwrap();
    assert!(om_broker::is_instrument_master_fresh(&conn, fixed_now()).unwrap());
    assert!(
        !om_broker::is_instrument_master_fresh(&conn, fixed_now() + Duration::days(1)).unwrap()
    );
}

// ---------------------------------------------------------------------------
// Scope gap: OAuth callback parser, SNTP RFC 4330 codec, egress IP, Curl stdin config & loopback test
// ---------------------------------------------------------------------------

#[test]
fn net_oauth_parser_sntp_codec_egress_ip_and_curl_stdin_config() {
    // 1) OAuth callback parser
    assert_eq!(
        om_broker::parse_oauth_callback_target(
            "/callback?action=login&status=success&request_token=tok_abc%2B123"
        )
        .unwrap(),
        "tok_abc+123"
    );
    assert!(matches!(
        om_broker::parse_oauth_callback_target("/callback?status=error&request_token=tok"),
        Err(BrokerError::SessionExpired(_))
    ));

    // 2) SNTP RFC 4330 packet encode + decode round-trip
    let expected_utc = fixed_now();
    let pkt = encode_sntp_server_reply(expected_utc);
    let decoded = om_broker::decode_sntp_transmit_utc(&pkt).unwrap();
    assert_eq!(decoded.timestamp(), expected_utc.timestamp());

    // 3) Egress IP lookup validates IPv4 and rejects garbage
    let ip_http = QueuedHttp::new(vec![
        Ok(HttpResponse {
            status: 200,
            body: b"198.51.100.42\n".to_vec(),
        }),
        Ok(HttpResponse {
            status: 200,
            body: b"not-an-ip".to_vec(),
        }),
    ]);
    assert_eq!(
        fetch_egress_ip(&ip_http, "https://api.ipify.org").unwrap(),
        "198.51.100.42"
    );
    assert!(matches!(
        fetch_egress_ip(&ip_http, "https://api.ipify.org"),
        Err(BrokerError::Parse(_))
    ));

    // 4) CurlHttpTransport passes Authorization & form fields cleanly via stdin config (never argv)
    let curl = CurlHttpTransport::default();
    let cfg = curl.build_curl_stdin_config(&HttpRequest {
        method: HttpMethod::Post,
        url: "https://api.kite.trade/orders/regular".into(),
        headers: vec![("Authorization".into(), "token key:secret".into())],
        form_body: vec![
            ("tradingsymbol".into(), "NIFTY 50".into()),
            ("quantity".into(), "10".into()),
        ],
    });
    assert!(cfg.contains("request = POST"));
    assert!(cfg.contains("tradingsymbol=NIFTY%2050&quantity=10"));
    assert!(cfg.contains("header = \"Authorization: token key:secret\""));
}

#[test]
#[ignore = "requires loopback TCP/UDP sockets outside sandbox"]
fn real_loopback_oauth_callback_and_sntp_udp_round_trip() {
    // 1) Real loopback OAuthCallbackListener (ignores /favicon.ico, captures request_token)
    let listener = OAuthCallbackListener::bind(0).unwrap();
    let addr = listener.local_addr();
    let client_thread = std::thread::spawn(move || {
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut sink = [0u8; 256];
        let _ = s1.read(&mut sink);
        drop(s1);

        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(
            b"GET /callback?request_token=tok_from_browser_99&status=success HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let mut resp = String::new();
        let _ = s2.read_to_string(&mut resp);
        assert!(resp.contains("200 OK"));
    });
    let tok = listener
        .wait_for_request_token(StdDuration::from_secs(2))
        .unwrap();
    client_thread.join().unwrap();
    assert_eq!(tok, "tok_from_browser_99");

    // 2) Real loopback UDP SNTP client & RFC 4330 decode
    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_sock.local_addr().unwrap();
    let expected_utc = fixed_now();
    let ntp_server = std::thread::spawn(move || {
        let mut req = [0u8; 48];
        let (_, peer) = server_sock.recv_from(&mut req).unwrap();
        assert_eq!(req[0], 0x23);
        let reply = encode_sntp_server_reply(expected_utc);
        server_sock.send_to(&reply, peer).unwrap();
    });
    let sntp = SntpClockClient::new(server_addr.to_string(), StdDuration::from_secs(2));
    let queried = sntp.query_utc().unwrap();
    ntp_server.join().unwrap();
    assert_eq!(queried.timestamp(), expected_utc.timestamp());
}
