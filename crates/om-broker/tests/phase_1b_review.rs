use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use om_broker::{
    decode_sntp_measurement, encode_sntp_server_reply, encode_sntp_server_reply_for_request,
    fetch_egress_ip, generate_oauth_state, is_us_dst_date, is_within_market_hours_ist,
    load_instruments_from_sqlite, market_hours_status_ist, parse_kite_binary_frame,
    parse_kite_instruments_csv, parse_kite_ws_text_postback,
    parse_oauth_callback_target_with_state, run_premarket_checks, search_instruments,
    validate_and_save_instruments_to_sqlite, BrokerAdapter, BrokerAdapterKind, BrokerError,
    CancelOrderRequest, CheckStatus, CommandOutput, CommandRunner, CurlHttpTransport, HttpMethod,
    HttpRequest, HttpResponse, HttpTransport, HttpTransportError, InstrumentParseReport,
    InstrumentRefreshGuard, InstrumentSearchQuery, KiteCliAdapter, KiteConnectAdapter,
    KiteSessionManager, LedgerPolicyBlockRecorder, MarginsSnapshot, MarketCalendar,
    MarketHoursStatus, ModifyOrderRequest, OAuthCallbackListener, PlaceOrderRequest,
    PolicyBlockRecorder, PreMarketInputs, PreMarketVerdict, SegmentMargin, SessionInfo,
    SessionState, SntpClockClient, SntpMeasurement, StalenessTracker, SubscriptionAllocator,
    SubscriptionPriority, SystemCommandRunner, TickFreshness, TickMode, WsPostbackBuffer,
    WsTextPostback, MAX_SNTP_ROUND_TRIP_DELAY_MS,
};
use om_domain::{
    ClientTag, Exchange, KiteBrokerStatus, MarketProtection, Money, OmConfig, Order, OrderRole,
    OrderSource, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_storage::{
    AccountRecord, InMemoryAuditAnchor, InMemorySecretStore, KeychainError, Ledger, SecretStore,
    SecretString,
};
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
        broker_order_id: "261231000100".into(),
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
        broker_order_id: "261231000100".into(),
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
            "400 DataException unclear (OMS reply unreadable, R2-MF1)",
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
            "exit 1 DataException unclear (R2-MF1)",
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
            let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &runner)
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
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_runner)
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
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    let mut ten = parsed.instruments.clone();
    for i in 0..5u64 {
        let mut extra = parsed.instruments[1].clone();
        extra.instrument_token = 900_000 + i;
        extra.tradingsymbol = format!("STOCK{i}");
        ten.push(extra);
    }
    let test_guard = InstrumentRefreshGuard::with_min_instruments(1);
    validate_and_save_instruments_to_sqlite(
        &mut conn,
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
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 1) Header-only CSV MUST NOT wipe existing rows!
    let header_only = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(&mut conn, &header_only, &test_guard).is_err());
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 2) >50% row-count drop (10 -> 2) MUST NOT wipe existing rows!
    let shrunk = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         408065,1594,INFY,INFOSYS,1500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(&mut conn, &shrunk, &test_guard).is_err());
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 10);

    // 3) High malformed ratio (>5%) MUST NOT wipe existing rows!
    let high_bad = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
         BADTOK,2885,BROKEN,BROKEN,2500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    assert!(validate_and_save_instruments_to_sqlite(&mut conn, &high_bad, &test_guard).is_err());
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
    let mono_now = std::time::Instant::now();
    tracker.register_token(408065, Exchange::NSE);
    assert_eq!(
        tracker.freshness(408065, now, mono_now),
        TickFreshness::NoTickReceived
    );
    assert!(tracker.is_stale(408065, now, mono_now));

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
            stdout: r#"{"dry_run":true,"method":"PUT","path":"/orders/regular/261231000100"}"#
                .into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true,"method":"DELETE","path":"/orders/regular/261231000100"}"#
                .into(),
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
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    validate_and_save_instruments_to_sqlite(
        &mut conn,
        &r2,
        &InstrumentRefreshGuard::with_min_instruments(1),
    )
    .unwrap();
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

    // 4) CurlHttpTransport passes -q first, uses /usr/bin/curl on Unix, disables retries, enables gzip!
    let curl = CurlHttpTransport::default();
    assert_eq!(CurlHttpTransport::cli_args()[0], "-q");
    #[cfg(unix)]
    assert_eq!(curl.binary, "/usr/bin/curl");
    let cfg = curl.build_curl_stdin_config(&HttpRequest {
        method: HttpMethod::Post,
        url: "https://api.kite.trade/orders/regular".into(),
        headers: vec![("Authorization".into(), "token key:secret".into())],
        form_body: vec![
            ("tradingsymbol".into(), "NIFTY 50".into()),
            ("quantity".into(), "10".into()),
        ],
    });
    assert!(cfg.contains("retry = 0"));
    assert!(cfg.contains("compressed"));
    assert!(cfg.contains("request = POST"));
    assert!(cfg.contains("tradingsymbol=NIFTY%2050&quantity=10"));
    assert!(cfg.contains("header = \"Authorization: token key:secret\""));
}

// ---------------------------------------------------------------------------
// Round 2 regression tests: Migrations, Session, CLI, Instruments, WS, SNTP
// ---------------------------------------------------------------------------

#[test]
fn r2_migration_002_is_atomic_and_reopen_safe() {
    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    let max_v: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(max_v >= 2);
    let has_v2: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_v2, 1);

    // Simulate an interrupted Migration 002 transaction rolling back before commit:
    // the DB remains cleanly at v1 and a subsequent run_migrations succeeds without duplicate-column error!
    let mut conn2 = Connection::open_in_memory().unwrap();
    {
        let tx = conn2.transaction().unwrap();
        tx.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_utc TEXT NOT NULL);
             CREATE TABLE instruments (instrument_token INTEGER, valid_date TEXT, exchange TEXT, tradingsymbol TEXT, name TEXT, expiry TEXT, strike_dec TEXT, lot_size INTEGER, tick_size_dec TEXT);
             INSERT INTO schema_migrations VALUES (1, '2026-12-31T00:00:00Z');",
        )
        .unwrap();
        tx.commit().unwrap();
    }
    {
        let tx = conn2.transaction().unwrap();
        tx.execute(
            "ALTER TABLE instruments ADD COLUMN instrument_type TEXT NOT NULL DEFAULT ''",
            [],
        )
        .unwrap();
        drop(tx); // simulated crash rolls back partial ALTER!
    }
    om_storage::migrations::run_migrations(&mut conn2).unwrap();
    let v: i64 = conn2
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(v >= 2);
}

#[test]
fn r2_inc1_inc2_sf2_session_pinning_after_clear_keychain_error_and_late_403() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ControllableSecretStore {
        inner: InMemorySecretStore,
        fail_read_pinned: AtomicBool,
        fail_write_session: AtomicBool,
        fail_delete_session: AtomicBool,
    }
    impl SecretStore for ControllableSecretStore {
        fn set_secret(&self, key: &str, value: &SecretString) -> Result<(), KeychainError> {
            if self.fail_write_session.load(Ordering::SeqCst) && key.ends_with(":kite_session") {
                return Err(KeychainError::Backend(
                    "simulated keychain write fail".into(),
                ));
            }
            self.inner.set_secret(key, value)
        }
        fn get_secret(&self, key: &str) -> Result<SecretString, KeychainError> {
            if self.fail_read_pinned.load(Ordering::SeqCst) && key.ends_with(":kite_pinned_user_id")
            {
                return Err(KeychainError::Backend(
                    "simulated keychain read fail".into(),
                ));
            }
            self.inner.get_secret(key)
        }
        fn delete_secret(&self, key: &str) -> Result<(), KeychainError> {
            if self.fail_delete_session.load(Ordering::SeqCst) && key.ends_with(":kite_session") {
                return Err(KeychainError::Backend(
                    "simulated keychain delete fail".into(),
                ));
            }
            self.inner.delete_secret(key)
        }
    }

    let store = ControllableSecretStore {
        inner: InMemorySecretStore::default(),
        fail_read_pinned: AtomicBool::new(false),
        fail_write_session: AtomicBool::new(false),
        fail_delete_session: AtomicBool::new(false),
    };
    let mut mgr =
        KiteSessionManager::new("puneet-main", TradingMode::Paper, "06:00", &store).unwrap();
    mgr.store_app_credentials(&SecretString::new("k1"), &SecretString::new("s1"))
        .unwrap();

    // 1) Initial login as AB1234 pins dedicated key `kite_pinned_user_id`.
    let t_ab = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_v1"}}"#
            .to_vec(),
    })]);
    mgr.exchange_request_token(&t_ab, "r1", fixed_now())
        .unwrap();

    // 2) R2-INC1: clear_session() MUST NOT erase pinned user_id! A new manager (restart) still blocks OTHER99!
    mgr.clear_session().unwrap();
    let mut restarted =
        KiteSessionManager::new("puneet-main", TradingMode::Paper, "06:00", &store).unwrap();
    let t_other = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"OTHER99","access_token":"tok_other"}}"#
            .to_vec(),
    })]);
    assert!(matches!(
        restarted.exchange_request_token(&t_other, "r_other", fixed_now()),
        Err(BrokerError::SessionExpired(msg)) if msg.contains("pinned 'AB1234'")
    ));

    // 3) R2-INC1: Keychain read error on pinned user_id MUST refuse login fail-closed!
    store.fail_read_pinned.store(true, Ordering::SeqCst);
    let t_never = QueuedHttp::new(vec![]);
    assert!(matches!(
        restarted.exchange_request_token(&t_never, "r2", fixed_now()),
        Err(BrokerError::Storage(_))
    ));
    assert_eq!(t_never.call_count(), 0);
    store.fail_read_pinned.store(false, Ordering::SeqCst);

    // 4) Re-login cleanly as AB1234 with tok_v2.
    let t_v2 = QueuedHttp::new(vec![Ok(HttpResponse {
        status: 200,
        body: br#"{"status":"success","data":{"user_id":"AB1234","access_token":"tok_v2"}}"#
            .to_vec(),
    })]);
    restarted
        .exchange_request_token(&t_v2, "r_v2", fixed_now())
        .unwrap();

    // 5) R2-SF2: Late 403 for OLD token ("tok_v1") MUST NOT kill the new tok_v2 login!
    restarted
        .mark_signed_out_elsewhere_for_token("tok_v1")
        .unwrap();
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedIn
    );

    // 6) R2-INC2: 403 for ACTIVE token ("tok_v2") when Keychain write FAILS still marks SignedOutElsewhere in memory!
    store.fail_write_session.store(true, Ordering::SeqCst);
    assert!(restarted
        .mark_signed_out_elsewhere_for_token("tok_v2")
        .is_err());
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );
    assert!(matches!(
        restarted.load_active_auth(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));

    // Self-review guard: a failed clear_session() MUST NOT clear signed_out_in_memory and unmask
    // the stale Keychain bundle as SignedIn!
    store.fail_delete_session.store(true, Ordering::SeqCst);
    assert!(restarted.clear_session().is_err());
    assert_eq!(
        restarted.session_info(fixed_now()).state,
        SessionState::SignedOutElsewhere
    );
    store.fail_delete_session.store(false, Ordering::SeqCst);
}

#[test]
fn r2_inc3_inc4_sf6_act12_without_order_grandchild_timeout_and_cli_modify_validity() {
    // 1) R2-INC3: ACT-12 block on cancel (internal_id=None) AND place with unknown internal_id
    // MUST still persist POLICY_BLOCK rows into audit_log (no orders FK required)!
    let ledger = Ledger::open_in_memory(
        SecretString::new("audit-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    let shared_ledger = Mutex::new(ledger);
    let recorder = LedgerPolicyBlockRecorder::new(&shared_ledger);
    let empty_runner = QueuedCli::new(vec![]);
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&recorder)
        .with_clock(fixed_now);

    let err1 = cli
        .cancel_order(&CancelOrderRequest {
            internal_id: None,
            broker_order_id: "261231000001".into(),
            source: OrderSource::Schedule {
                schedule_id: "sched-9".into(),
            },
            confirm: true,
        })
        .unwrap_err();
    assert!(matches!(
        err1,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: None,
            ..
        }
    ));

    let mut unknown_order_req = sample_place_req(OrderType::Limit, None);
    unknown_order_req.source = OrderSource::AlertRule {
        alert_id: "alt-9".into(),
    };
    let err2 = cli.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err2,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: None,
            ..
        }
    ));

    {
        let mut guard = shared_ledger.lock().unwrap();
        let count: i64 = guard
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM audit_log WHERE event_type = 'POLICY_BLOCK'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert!(guard.verify_audit_chain().is_ok());
    }

    // Failing PolicyBlockRecorder surfaces its error via audit_error: Some(...)!
    struct FailingRecorder;
    impl PolicyBlockRecorder for FailingRecorder {
        fn record_act12_block(
            &self,
            _internal_id: Option<Uuid>,
            _order_source: &OrderSource,
            _action: &str,
            _now_utc: DateTime<Utc>,
        ) -> Result<(), String> {
            Err("audit disk full".into())
        }
    }
    let cli_fail_rec = KiteCliAdapter::new("puneet-main", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&FailingRecorder)
        .with_clock(fixed_now);
    let err3 = cli_fail_rec.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err3,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: Some(ref e),
            ..
        } if e.contains("audit disk full")
    ));

    // Missing PolicyBlockRecorder also surfaces audit_error: Some(...) so unwired auditing is never silent!
    let cli_no_rec = KiteCliAdapter::new("puneet-main", TradingMode::Live, &empty_runner);
    let err4 = cli_no_rec.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err4,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: Some(ref e),
            ..
        } if e.contains("no PolicyBlockRecorder")
    ));

    // Contradictory dry_run=true when confirm=true MUST fail safely as AmbiguousNetwork!
    let bad_dry_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_bad_dry = KiteCliAdapter::new("puneet-main", TradingMode::Live, &bad_dry_runner)
        .with_expected_user_id("AB1234");
    assert!(matches!(
        cli_bad_dry.place_order(&sample_place_req(OrderType::Limit, None)),
        Err(BrokerError::AmbiguousNetwork(_))
    ));

    // 2) R2-SF6 & R5-1: CLI modify_order forwards `--order-id <ID>` and `--validity IOC`!
    let mod_runner = QueuedCli::new(vec![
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
    let cli_mod = KiteCliAdapter::new("puneet-main", TradingMode::Live, &mod_runner)
        .with_expected_user_id("AB1234");
    let mut ioc_mod = sample_modify_req(OrderType::Limit, None);
    ioc_mod.validity = Validity::Ioc;
    cli_mod.modify_order(&ioc_mod).unwrap();
    let sent_args = mod_runner.calls.lock().unwrap()[1].clone();
    let id_idx = sent_args
        .iter()
        .position(|a| a == "--order-id")
        .expect("--order-id flag must be passed on modify_order");
    assert_eq!(sent_args[id_idx + 1], "261231000100");
    let val_idx = sent_args
        .iter()
        .position(|a| a == "--validity")
        .expect("--validity flag must be passed on modify_order");
    assert_eq!(sent_args[val_idx + 1], "IOC");

    // 3) R2-INC4: Grandchild holding stdout pipe is killed with its process group promptly!
    let start = std::time::Instant::now();
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_millis(250));
    let timeout_err = runner
        .run("/bin/sh", &["-c".into(), "sleep 6 & wait".into()])
        .unwrap_err();
    let elapsed = start.elapsed();
    assert!(timeout_err.contains("timed out"), "got: {timeout_err}");
    assert!(
        elapsed < StdDuration::from_secs(2),
        "grandchild held pipe open too long: {elapsed:?}"
    );
}

#[test]
fn r2_sf4_sf5_sf8_per_exchange_drop_duplicates_negative_tick_and_holidays_toml() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    // 1) R2-SF4: Default guard rejects a 1-row first download!
    let one_row = parse_kite_instruments_csv(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
         408065,1594,INFY,INFOSYS,1500,,0,0.05,1,EQ,NSE,NSE\n",
        today,
    )
    .unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    assert!(validate_and_save_instruments_to_sqlite(
        &mut conn,
        &one_row,
        &InstrumentRefreshGuard::default(),
    )
    .is_err());

    // 2) R2-SF4: Losing every MCX row (40% overall drop: 20 -> 12) MUST be rejected by per-exchange guard!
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
    validate_and_save_instruments_to_sqlite(&mut conn, &r20, &guard_small).unwrap();
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 20);

    let mut csv_no_mcx = String::from(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
    );
    for i in 1..=12u64 {
        csv_no_mcx.push_str(&format!("{i},{i},NSE{i},NSE{i},100,,0,0.05,1,EQ,NSE,NSE\n"));
    }
    let r_no_mcx = parse_kite_instruments_csv(&csv_no_mcx, today).unwrap();
    let err =
        validate_and_save_instruments_to_sqlite(&mut conn, &r_no_mcx, &guard_small).unwrap_err();
    assert!(err.to_string().contains("MCX"), "got: {err}");
    assert_eq!(load_instruments_from_sqlite(&conn).unwrap().len(), 20);

    // 3) R2-SF5 & R3-5: Identical duplicate collapsed cleanly; conflicting duplicate QUARANTINED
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

    // 4) R2-SF8: Negative-price packet skipped & counted without discarding good ticks in frame!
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

    // 5) R2-SC2: Load real config/holidays.toml cleanly!
    let cal = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml")).unwrap();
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
fn r2_sf7_sntp_rejects_li3_stratum16_originate_mismatch_and_computes_offset() {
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

    // R2-SF3: parse_oauth_callback_target rejects wrong path and missing status=success
    assert!(
        om_broker::parse_oauth_callback_target("/other?request_token=x&status=success").is_err()
    );
    assert!(om_broker::parse_oauth_callback_target("/callback?request_token=x").is_err());
}

// ===========================================================================
// ROUND 3 REVIEW REGRESSION TESTS
// ===========================================================================

#[test]
fn r3_1_curl_globoff_and_broker_order_id_validation_blocks_ranges_and_traversal() {
    // 1) CurlHttpTransport stdin config includes `globoff` so `[...]` / `{...}` can never expand!
    let curl = CurlHttpTransport::default();
    let cfg = curl.build_curl_stdin_config(&HttpRequest {
        method: HttpMethod::Delete,
        url: "https://api.kite.trade/orders/regular/261231000100".into(),
        headers: Vec::new(),
        form_body: Vec::new(),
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
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_runner);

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
fn r3_2_premarket_uses_sntp_offset_not_elapsed_time_and_rejects_high_rtt() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let cal = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml")).unwrap();

    let live_session = SessionInfo {
        account_id: "puneet-main".into(),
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
fn r3_3_r3_4_r3_5_holidays_2026_2027_first_download_guards_and_quarantined_duplicates() {
    // 1) R3-3: config/holidays.toml covers 2026 & 2027 across NSE/NFO/BSE/BFO/CDS/MCX,
    //    including 2027-01-26 Republic Day, 2026-11-08 Diwali Muhurat, MCX evening-only Holi,
    //    and CDS Annual Bank Closing!
    let cal = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml")).unwrap();
    assert!(cal.has_coverage_for_year(2026));
    assert!(cal.has_coverage_for_year(2027));
    assert!(!cal.has_coverage_for_year(2028));

    // 2027-01-26 Republic Day: confirmed closed for NSE/NFO/BSE/BFO; provisional uncertain for CDS/MCX (R7-3)!
    let rep_2027 = DateTime::parse_from_rfc3339("2027-01-26T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for ex in [Exchange::NSE, Exchange::NFO, Exchange::BSE, Exchange::BFO] {
        assert_eq!(
            market_hours_status_ist(ex, rep_2027, &cal),
            MarketHoursStatus::Closed,
            "{ex} must be confirmed closed on 2027-01-26"
        );
        assert!(!is_within_market_hours_ist(ex, rep_2027, &cal));
    }
    for ex in [Exchange::CDS, Exchange::MCX] {
        assert_eq!(
            market_hours_status_ist(ex, rep_2027, &cal),
            MarketHoursStatus::UncertainProvisional {
                in_provisional_window: false
            }
        );
        assert!(!is_within_market_hours_ist(ex, rep_2027, &cal));
    }

    // 2026-11-08 Sunday Diwali Muhurat Trading is provisional (`confirmed = false`), so
    // `market_hours_status_ist` reports `UncertainProvisional` (never blindly `Open`, R5-4)!
    let muhurat_2026 = DateTime::parse_from_rfc3339("2026-11-08T18:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for ex in [Exchange::NSE, Exchange::MCX, Exchange::BFO] {
        assert_eq!(
            market_hours_status_ist(ex, muhurat_2026, &cal),
            MarketHoursStatus::UncertainProvisional {
                in_provisional_window: true
            }
        );
        assert!(!is_within_market_hours_ist(ex, muhurat_2026, &cal));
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
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let now_2028 = DateTime::parse_from_rfc3339("2028-01-10T10:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let today_2028 = NaiveDate::from_ymd_opt(2028, 1, 10).unwrap();
    let paper_session = SessionInfo {
        account_id: "puneet-main".into(),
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
    // R3-5: Conflicting duplicates also trigger a visible pre-market warning!
    let inst_check = rep_2028
        .checks
        .iter()
        .find(|c| c.id == "instruments")
        .unwrap();
    assert_eq!(inst_check.status, CheckStatus::Warn);
    assert!(inst_check.detail.contains("408065"));

    // 2) R3-4: Default InstrumentRefreshGuard rejects a 100-row NSE-only first download
    //    AND rejects a download missing required traded exchanges!
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let mut csv_100_nse = String::from(
        "instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n",
    );
    for i in 1..=100u64 {
        csv_100_nse.push_str(&format!("{i},{i},NSE{i},NSE{i},100,,0,0.05,1,EQ,NSE,NSE\n"));
    }
    let r100 = parse_kite_instruments_csv(&csv_100_nse, today).unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    om_storage::migrations::run_migrations(&mut conn).unwrap();
    assert!(validate_and_save_instruments_to_sqlite(
        &mut conn,
        &r100,
        &InstrumentRefreshGuard::default(),
    )
    .is_err());

    // Even if total threshold is lowered to 50, requiring MCX >= 5 rejects NSE-only first download!
    let mut req_ex = std::collections::HashMap::new();
    req_ex.insert(Exchange::NSE, 10);
    req_ex.insert(Exchange::MCX, 5);
    let ex_guard = InstrumentRefreshGuard::with_min_instruments(50).with_min_per_exchange(req_ex);
    let err = validate_and_save_instruments_to_sqlite(&mut conn, &r100, &ex_guard).unwrap_err();
    assert!(err.to_string().contains("MCX"), "got: {err}");

    // 3) R3-5: Conflicting duplicate token (lot size 50 vs 75) is NEVER saved to SQLite!
    let conflict_csv = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
738561,2885,RELIANCE,RELIANCE,2500,,0,0.05,1,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,50,EQ,NSE,NSE\n\
408065,1594,INFY,INFOSYS,1500,,0,0.05,75,EQ,NSE,NSE\n";
    let conflict_rep = parse_kite_instruments_csv(conflict_csv, today).unwrap();
    assert_eq!(conflict_rep.conflicting_duplicates, vec![408065]);
    let saved = validate_and_save_instruments_to_sqlite(
        &mut conn,
        &conflict_rep,
        &InstrumentRefreshGuard::with_min_instruments(1),
    )
    .unwrap();
    assert_eq!(saved, 1);
    let loaded = load_instruments_from_sqlite(&conn).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].instrument_token, 738561);
}

#[test]
fn r3_m1_m2_cli_stdin_null_and_oauth_state_binding() {
    // 1) R3-M1: SystemCommandRunner uses Stdio::null() so a command waiting on stdin exits immediately!
    let start = std::time::Instant::now();
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_secs(5));
    let out = runner
        .run("/bin/sh", &["-c".into(), "read line; echo done".into()])
        .unwrap();
    assert!(
        start.elapsed() < StdDuration::from_secs(1),
        "stdin prompt should hit EOF immediately, took {:?}",
        start.elapsed()
    );
    assert_eq!(out.stdout.trim(), "done");

    // 2) R3-M2: OAuth login URL carries `redirect_params=state%3D...` and callback validates state!
    let store = InMemorySecretStore::default();
    let mgr = KiteSessionManager::new("puneet-main", TradingMode::Paper, "06:00", &store).unwrap();
    mgr.store_app_credentials(&SecretString::new("api_k"), &SecretString::new("api_s"))
        .unwrap();
    let state = generate_oauth_state();
    assert!(state.len() >= 16);
    let login_url = mgr.build_login_url_with_state(&state).unwrap();
    assert!(login_url.contains(&format!("redirect_params=state%3D{state}")));

    assert_eq!(
        parse_oauth_callback_target_with_state(
            &format!("/callback?request_token=tok9&status=success&state={state}"),
            Some(&state)
        )
        .unwrap(),
        "tok9"
    );
    assert!(parse_oauth_callback_target_with_state(
        "/callback?request_token=tok9&status=success&state=wrong_state",
        Some(&state)
    )
    .is_err());
    assert!(parse_oauth_callback_target_with_state(
        "/callback?request_token=tok9&status=success",
        Some(&state)
    )
    .is_err());
}

// ===========================================================================
// ROUND 4 PRE-LIVE HARDENING TESTS
// ===========================================================================

#[test]
fn r4_1_index_duplicate_segment_keeps_indices_row_while_quarantining_trading_conflicts() {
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

#[test]
fn r4_2_r4_3_r4_4_stale_clock_missing_calendar_and_unconfirmed_muhurat_warnings() {
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let cal = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml")).unwrap();
    let now = fixed_now();
    let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

    let live_session = SessionInfo {
        account_id: "puneet-main".into(),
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

    // 1) R4-2: Stale clock measurement (taken 2 days ago) MUST halt automation in Live mode!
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

    // 2) R4-3: calendar: None in Live MUST NOT return Ready; it warns on holiday_calendar!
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

    // 3) R4-4: Approaching unconfirmed Diwali Muhurat session (2026-11-08 & 2027-10-29) warns!
    for (check_ts, check_date, expected_muhurat) in [
        ("2026-11-01T09:00:00+05:30", (2026, 11, 1), "2026-11-08"),
        ("2027-10-20T09:00:00+05:30", (2027, 10, 20), "2027-10-29"),
    ] {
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
}

// ===========================================================================
// ROUND 5 ARCHITECTURE & CODE REVIEW REGRESSION TESTS
// ===========================================================================

#[test]
fn r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel() {
    // Runs dry-run (confirm=false) commands against the REAL installed `kite` executable
    // with a unique non-existent `--config` path per run (zero credentials, zero network, zero writes, R7-M2).
    // Set `OM_REQUIRE_KITE_CLI=1` in release CI to make missing `kite` a hard failure (R7-M1).
    let version_out = match std::process::Command::new("kite").arg("--version").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => {
            if std::env::var("OM_REQUIRE_KITE_CLI").as_deref() == Ok("1") {
                panic!("OM_REQUIRE_KITE_CLI=1 is set, but `kite` binary was not found in PATH");
            }
            eprintln!(
                "SKIPPED r5_1_kite_cli_contract_against_installed_binary_place_modify_cancel: `kite` binary not found in PATH"
            );
            return;
        }
    };
    eprintln!("Running Kite CLI contract test against installed `{version_out}`");

    let unique_cfg = std::env::temp_dir().join(format!("om_kite_contract_{}.json", Uuid::now_v7()));
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_secs(5));
    let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &runner)
        .with_config_path(unique_cfg.to_string_lossy().into_owned());

    let mut place_req = sample_place_req(OrderType::Limit, None);
    place_req.confirm = false;
    let place_ack = cli.place_order(&place_req).unwrap();
    assert!(place_ack.dry_run);

    let mut slm_place_req =
        sample_place_req(OrderType::StopLossMarket, Some(MarketProtection::Auto));
    slm_place_req.confirm = false;
    slm_place_req.validity = Validity::TtlMinutes(5);
    assert!(cli.place_order(&slm_place_req).unwrap().dry_run);

    let mut modify_req = sample_modify_req(OrderType::Limit, None);
    modify_req.confirm = false;
    modify_req.validity = Validity::Ioc;
    let modify_ack = cli.modify_order(&modify_req).unwrap();
    assert!(modify_ack.dry_run);
    assert_eq!(modify_ack.broker_order_id, "261231000100");

    let mut slm_modify_req =
        sample_modify_req(OrderType::StopLossMarket, Some(MarketProtection::Auto));
    slm_modify_req.confirm = false;
    assert!(cli.modify_order(&slm_modify_req).unwrap().dry_run);

    let mut cancel_req = sample_cancel_req();
    cancel_req.confirm = false;
    let cancel_ack = cli.cancel_order(&cancel_req).unwrap();
    assert!(cancel_ack.dry_run);
    assert_eq!(cancel_ack.broker_order_id, "261231000100");
}

#[test]
fn r5_2_cli_account_identity_blocks_missing_unpinned_or_mismatched_user() {
    // 1) session_info() populates user_id from `kite --json user profile` and flags mismatches!
    let ok_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_ok = KiteCliAdapter::new("puneet-main", TradingMode::Live, &ok_runner)
        .with_expected_user_id("AB1234");
    let info = cli_ok.session_info(fixed_now());
    assert_eq!(info.state, SessionState::SignedIn);
    assert_eq!(info.user_id.as_deref(), Some("AB1234"));

    // Mismatched profile in session_info() reports Unauthenticated!
    let mismatch_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"OTHER99"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_mismatch = KiteCliAdapter::new("puneet-main", TradingMode::Live, &mismatch_runner)
        .with_expected_user_id("AB1234");
    assert_eq!(
        cli_mismatch.session_info(fixed_now()).state,
        SessionState::Unauthenticated
    );

    // R8-1: Unpinned Paper-mode CLI adapter MUST ALSO report Unauthenticated in session_info(),
    // consistent with account reads requiring a pinned expected_user_id!
    let unpinned_paper_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_unpinned_paper =
        KiteCliAdapter::new("puneet-main", TradingMode::Paper, &unpinned_paper_runner);
    assert_eq!(
        cli_unpinned_paper.session_info(fixed_now()).state,
        SessionState::Unauthenticated
    );

    // 2) Live mutations without expected_user_id pinned are refused with ZERO CLI calls!
    let unpinned_runner = QueuedCli::new(vec![]);
    let cli_unpinned = KiteCliAdapter::new("puneet-main", TradingMode::Live, &unpinned_runner);
    assert!(matches!(
        cli_unpinned.place_order(&sample_place_req(OrderType::Limit, None)),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.modify_order(&sample_modify_req(OrderType::Limit, None)),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.cancel_order(&sample_cancel_req()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(unpinned_runner.call_count(), 0);

    // 3) Live mutations when `user profile` returns wrong user OR missing user_id NEVER run order command!
    for bad_profile in [r#"{"user_id":"OTHER99"}"#, r#"{}"#] {
        for op in ["place", "modify", "cancel"] {
            let runner = QueuedCli::new(vec![Ok(CommandOutput {
                exit_code: 0,
                stdout: bad_profile.into(),
                stderr: String::new(),
            })]);
            let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &runner)
                .with_expected_user_id("AB1234");
            let res = match op {
                "place" => cli
                    .place_order(&sample_place_req(OrderType::Limit, None))
                    .map(|_| ()),
                "modify" => cli
                    .modify_order(&sample_modify_req(OrderType::Limit, None))
                    .map(|_| ()),
                "cancel" => cli.cancel_order(&sample_cancel_req()).map(|_| ()),
                _ => unreachable!(),
            };
            assert!(
                matches!(res, Err(BrokerError::SessionExpired(_))),
                "bad_profile={bad_profile} op={op} must fail SessionExpired, got {res:?}"
            );
            // Only the 1 `user profile` check ran; the order command NEVER ran!
            assert_eq!(runner.call_count(), 1);
            assert_eq!(
                runner.calls.lock().unwrap()[0],
                vec!["--json", "user", "profile"]
            );
        }
    }
}

#[test]
fn r5_3_r5_4_monotonic_freshness_rejects_future_ticks_and_unconfirmed_sessions_halt_automation() {
    let cal = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml")).unwrap();
    let market_open = DateTime::parse_from_rfc3339("2026-12-31T10:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let mut tracker = StalenessTracker::with_calendar(5, cal.clone());

    // 1) R5-3: Future-dated tick (clock rolled backwards by 60s) MUST NOT be Fresh or feed-healthy!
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

    // Dual-clock default APIs (R6-1, R7-1): BOTH monotonic and wall-clock UTC must agree!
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

    // 1c) R6-1 macOS sleep simulation: wall clock jumped +1 hour while Instant only moved +1s!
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

    // 1d) R7-1 consistency: 20s monotonic elapsed + 1s UTC elapsed -> ALL default methods agree!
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

    // 1e) R7-3: Provisional MCX/CDS 2027 calendar:
    //     - Listed holiday/special session (2027-03-10 11:30 IST) -> UncertainProvisional / UncertainMarketHours
    //     - Regular weekday in hours (2027-01-04 11:00 IST) -> Open / Fresh when ticks arrive
    //     - Regular weekday outside hours (2027-01-05 03:00 IST) -> Closed / MarketClosed
    let mcx_2027_mar10 = DateTime::parse_from_rfc3339("2027-03-10T11:30:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, mcx_2027_mar10, &cal),
        MarketHoursStatus::UncertainProvisional {
            in_provisional_window: false
        }
    );
    tracker.record_tick_mono(555001, Exchange::MCX, mcx_2027_mar10, t0_mono);
    assert_eq!(
        tracker.freshness(555001, mcx_2027_mar10, t0_mono),
        TickFreshness::UncertainMarketHours
    );
    assert!(tracker.is_stale(555001, mcx_2027_mar10, t0_mono));

    let regular_2027_open = DateTime::parse_from_rfc3339("2027-01-04T11:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    for (tok, ex) in [(555002u64, Exchange::MCX), (555003u64, Exchange::CDS)] {
        assert_eq!(
            market_hours_status_ist(ex, regular_2027_open, &cal),
            MarketHoursStatus::Open
        );
        tracker.record_tick_mono(tok, ex, regular_2027_open, t0_mono);
        assert_eq!(
            tracker.freshness(
                tok,
                regular_2027_open + Duration::seconds(1),
                t0_mono + StdDuration::from_secs(1)
            ),
            TickFreshness::Fresh
        );
    }

    let regular_2027_closed = DateTime::parse_from_rfc3339("2027-01-05T03:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        market_hours_status_ist(Exchange::MCX, regular_2027_closed, &cal),
        MarketHoursStatus::Closed
    );
    assert_eq!(
        tracker.freshness(555002, regular_2027_closed, t0_mono),
        TickFreshness::MarketClosed
    );

    // 1d) R6-2: Live pre-market check on 2027-01-04 warns because MCX & CDS 2027 calendars are provisional!
    let cfg_2027 = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let jan_4_2027_ts = DateTime::parse_from_rfc3339("2027-01-04T09:00:00+05:30")
        .unwrap()
        .with_timezone(&Utc);
    let jan_4_2027 = NaiveDate::from_ymd_opt(2027, 1, 4).unwrap();
    let live_session_2027 = SessionInfo {
        account_id: "puneet-main".into(),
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
    assert_eq!(rep_2027.verdict, PreMarketVerdict::ReadyWithWarnings);
    let cal_item_2027 = rep_2027
        .checks
        .iter()
        .find(|c| c.id == "holiday_calendar")
        .unwrap();
    assert_eq!(cal_item_2027.status, CheckStatus::Warn);
    assert!(cal_item_2027.detail.contains("CDS"));
    assert!(cal_item_2027.detail.contains("MCX"));

    // 2) R5-4: Unconfirmed Diwali Muhurat date reports UncertainMarketHours (is_stale == true)
    //    and halts automation in Live pre-market checks!
    let muhurat_ts = DateTime::parse_from_rfc3339("2026-11-08T18:30:00+05:30")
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

    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let muhurat_date = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
    let live_session = SessionInfo {
        account_id: "puneet-main".into(),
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

#[test]
fn r5_5_order_ack_validates_format_and_matching_id_on_both_adapters() {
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
        let cli = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_runner)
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
    let cli_mm = KiteCliAdapter::new("puneet-main", TradingMode::Live, &cli_mm_runner)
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

fn session_copy<'a>(store: &'a InMemorySecretStore) -> KiteSessionManager<'a> {
    KiteSessionManager::new("puneet-main", TradingMode::Live, "06:00", store)
        .unwrap()
        .with_expected_user_id("AB1234")
}

// ===========================================================================
// ROUND 7 FINAL INTERFACE-FREEZE REGRESSION TESTS
// ===========================================================================

#[test]
fn r7_2_cli_account_scoped_reads_verify_identity_while_market_quotes_stay_lightweight() {
    // 1) Unpinned adapter refuses all 5 account-scoped reads with ZERO CLI calls!
    let unpinned_runner = QueuedCli::new(vec![]);
    let cli_unpinned = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &unpinned_runner);
    assert!(matches!(
        cli_unpinned.fetch_margins(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_orders(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_trades(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_positions(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_holdings(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(unpinned_runner.call_count(), 0);

    // 2) Mismatched authenticated profile refuses all 5 reads BEFORE invoking the data command!
    for op in ["margins", "orders", "trades", "positions", "holdings"] {
        let runner = QueuedCli::new(vec![Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"OTHER99"}"#.into(),
            stderr: String::new(),
        })]);
        let cli = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &runner)
            .with_expected_user_id("AB1234");
        let res = match op {
            "margins" => cli.fetch_margins(fixed_now()).map(|_| ()),
            "orders" => cli.fetch_orders().map(|_| ()),
            "trades" => cli.fetch_trades().map(|_| ()),
            "positions" => cli.fetch_positions(fixed_now()).map(|_| ()),
            "holdings" => cli.fetch_holdings().map(|_| ()),
            _ => unreachable!(),
        };
        assert!(
            matches!(res, Err(BrokerError::SessionExpired(_))),
            "op={op} must reject mismatched profile"
        );
        assert_eq!(runner.call_count(), 1);
        assert_eq!(
            runner.calls.lock().unwrap()[0],
            vec!["--json", "user", "profile"]
        );
    }

    // 3) Market-data quotes (`fetch_quote_raw`) do NOT add an extra `user profile` call!
    let quote_runner = QueuedCli::new(vec![Ok(CommandOutput {
        exit_code: 0,
        stdout: r#"{"NSE:INFY":{"last_price":1500.0}}"#.into(),
        stderr: String::new(),
    })]);
    let cli_q = KiteCliAdapter::new("puneet-main", TradingMode::Paper, &quote_runner)
        .with_expected_user_id("AB1234");
    let q = cli_q.fetch_quote_raw("NSE:INFY").unwrap();
    assert_eq!(q["NSE:INFY"]["last_price"], 1500.0);
    assert_eq!(quote_runner.call_count(), 1);
    assert_eq!(
        quote_runner.calls.lock().unwrap()[0],
        vec!["--json", "market", "quote", "NSE:INFY"]
    );
}

#[test]
#[ignore = "requires loopback TCP/UDP sockets outside sandbox"]
fn real_loopback_oauth_callback_and_sntp_udp_round_trip() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 1) Real loopback OAuthCallbackListener survives speculative empty connect, stray path,
    //    and missing status=success before capturing the real redirect (R2-SF3)!
    let listener = OAuthCallbackListener::bind(0).unwrap();
    let addr = listener.local_addr();
    let client_thread = std::thread::spawn(move || {
        // Speculative preconnect: open & immediately close (0 bytes)
        let s0 = TcpStream::connect(addr).unwrap();
        drop(s0);

        // Stray non-/callback path
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut sink = [0u8; 256];
        let _ = s1.read(&mut sink);
        drop(s1);

        // Stray /callback missing status=success
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(b"GET /callback?request_token=incomplete HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let _ = s2.read(&mut sink);
        drop(s2);

        // Non-GET method gets 405 and keeps waiting
        let mut s2b = TcpStream::connect(addr).unwrap();
        s2b.write_all(
            b"POST /callback?request_token=bad&status=success HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let _ = s2b.read(&mut sink);
        drop(s2b);

        // Callback with wrong OAuth state gets 400 and keeps waiting (R3-M2)
        let mut s2c = TcpStream::connect(addr).unwrap();
        s2c.write_all(
            b"GET /callback?request_token=evil&status=success&state=wrong_nonce HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let _ = s2c.read(&mut sink);
        drop(s2c);

        // Real Zerodha OAuth redirect split across two TCP writes with matching state
        let mut s3 = TcpStream::connect(addr).unwrap();
        s3.write_all(b"GET /call").unwrap();
        s3.flush().unwrap();
        std::thread::sleep(StdDuration::from_millis(15));
        s3.write_all(
            b"back?request_token=tok_from_browser_99&status=success&state=expected_nonce_42 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let mut resp = String::new();
        let _ = s3.read_to_string(&mut resp);
        assert!(resp.contains("200 OK"));
    });
    let tok = listener
        .wait_for_request_token_with_state(StdDuration::from_secs(3), Some("expected_nonce_42"))
        .unwrap();
    client_thread.join().unwrap();
    assert_eq!(tok, "tok_from_browser_99");

    // 2) Real loopback UDP SNTP client & RFC 4330 measurement
    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_sock.local_addr().unwrap();
    let ntp_server = std::thread::spawn(move || {
        let mut req = [0u8; 48];
        let (_, peer) = server_sock.recv_from(&mut req).unwrap();
        assert_eq!(req[0], 0x23);
        let now = Utc::now();
        let reply = encode_sntp_server_reply_for_request(&req, now, now);
        server_sock.send_to(&reply, peer).unwrap();
    });
    let sntp = SntpClockClient::new(server_addr.to_string(), StdDuration::from_secs(2));
    let meas = sntp.query_measurement().unwrap();
    ntp_server.join().unwrap();
    assert_eq!(meas.stratum, 2);
    assert!(meas.offset_ms.abs() < 2000);

    // 3) R2-MF2: Hostile ~/.curlrc with `retry = 2` MUST still send EXACTLY ONE POST!
    let fake_home = std::env::temp_dir().join(format!("om_curlrc_test_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::write(
        fake_home.join(".curlrc"),
        "retry = 2\nretry-delay = 0\nretry-all-errors\n",
    )
    .unwrap();

    let post_count = Arc::new(AtomicUsize::new(0));
    let http_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let pc = Arc::clone(&post_count);
    let server_t = std::thread::spawn(move || {
        let _ = http_listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + StdDuration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = http_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                pc.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror",
                );
            } else {
                std::thread::sleep(StdDuration::from_millis(10));
            }
        }
    });

    let prev_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &fake_home);
    let curl = CurlHttpTransport::default();
    let resp = curl
        .execute(&HttpRequest {
            method: HttpMethod::Post,
            url: format!("http://{http_addr}/orders/regular"),
            headers: Vec::new(),
            form_body: vec![("quantity".into(), "1".into())],
        })
        .unwrap();
    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    }
    server_t.join().unwrap();
    let _ = std::fs::remove_dir_all(&fake_home);
    assert_eq!(resp.status, 500);
    assert_eq!(
        post_count.load(Ordering::SeqCst),
        1,
        "hostile .curlrc retry=2 must never resend a POST order!"
    );

    // 4) R3-1: CurlHttpTransport `globoff` prevents `[1001-1003]` URL range expansion (sends 1 request, not 3)!
    let glob_count = Arc::new(AtomicUsize::new(0));
    let glob_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let glob_addr = glob_listener.local_addr().unwrap();
    let gc = Arc::clone(&glob_count);
    let glob_server = std::thread::spawn(move || {
        let _ = glob_listener.set_nonblocking(true);
        let deadline = std::time::Instant::now() + StdDuration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = glob_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                gc.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            } else {
                std::thread::sleep(StdDuration::from_millis(10));
            }
        }
    });
    let glob_resp = curl
        .execute(&HttpRequest {
            method: HttpMethod::Delete,
            url: format!("http://{glob_addr}/orders/regular/[1001-1003]"),
            headers: Vec::new(),
            form_body: Vec::new(),
        })
        .unwrap();
    glob_server.join().unwrap();
    assert_eq!(glob_resp.status, 400);
    assert_eq!(
        glob_count.load(Ordering::SeqCst),
        1,
        "curl globoff must prevent [1001-1003] range expansion into 3 DELETEs!"
    );
}
