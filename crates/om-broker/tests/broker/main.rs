//! Broker adapters, login, instruments, market data and pre-market checks, without a network.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use om_broker::{
    decode_sntp_measurement, encode_sntp_server_reply, encode_sntp_server_reply_for_request,
    fetch_egress_ip, generate_oauth_state, is_us_dst_date, is_within_market_hours_ist,
    market_hours_status_ist, parse_kite_binary_frame, parse_kite_instruments_csv,
    parse_kite_ws_text_postback, parse_oauth_callback_target_with_state, run_premarket_checks,
    search_instruments, validate_and_save_instruments, BrokerAdapter, BrokerAdapterKind,
    BrokerError, CancelOrderRequest, CheckStatus, CommandOutput, CommandRunner, CurlHttpTransport,
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
    InstrumentParseReport, InstrumentRefreshGuard, InstrumentSearchQuery, KiteCliAdapter,
    KiteConnectAdapter, KiteSessionManager, LedgerPolicyBlockRecorder, MarginsSnapshot,
    MarketCalendar, MarketHoursStatus, ModifyOrderRequest, OAuthCallbackListener,
    PlaceOrderRequest, PolicyBlockRecorder, PreMarketInputs, PreMarketVerdict, SegmentMargin,
    SessionInfo, SessionState, SntpClockClient, SntpMeasurement, StalenessTracker,
    SubscriptionAllocator, SubscriptionPriority, SystemCommandRunner, TickFreshness, TickMode,
    WsPostbackBuffer, WsTextPostback, MAX_SNTP_ROUND_TRIP_DELAY_MS,
};
use om_domain::{
    BrokerOrderStatus, ClientTag, Exchange, MarketProtection, Money, OmConfig, Order, OrderRole,
    OrderSource, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_storage::{
    AccountRecord, InMemoryAuditAnchor, InMemorySecretStore, KeychainError, Ledger, SecretStore,
    SecretString,
};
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
    let mut mgr = KiteSessionManager::new("test-account", mode, "06:00", store)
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

fn session_copy<'a>(store: &'a InMemorySecretStore) -> KiteSessionManager<'a> {
    KiteSessionManager::new("test-account", TradingMode::Live, "06:00", store)
        .unwrap()
        .with_expected_user_id("AB1234")
}

mod instruments;
mod kite_cli;
mod market_data;
mod orders;
mod premarket;
mod session;
