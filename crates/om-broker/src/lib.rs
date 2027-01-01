pub mod adapter;
pub mod instruments;
pub mod kite_cli;
pub mod kite_connect;
pub mod kite_ws;
pub mod net;
pub mod premarket;
pub mod session;

pub use adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerExecutionUpdate, BrokerTradeSnapshot,
    CancelOrderRequest, FetchBatch, HoldingSnapshot, HttpMethod, HttpRequest, HttpResponse,
    HttpTransport, HttpTransportError, MarginQuery, MarginsSnapshot, MarketTick,
    ModifyOrderRequest, MutationFailure, OrderMutationAck, PlaceOrderAck, PlaceOrderRequest,
    PositionEntry, PositionsFetchResult, PositionsSnapshot, QuoteDepthLevel, SegmentMargin,
    SessionInfo, SessionState, TickMode, UnsupportedBrokerRow,
};
pub use instruments::{
    diff_instrument_masters, is_instrument_master_fresh, latest_instrument_valid_date,
    load_instruments_from_sqlite, parse_kite_instruments_csv, save_instruments_to_sqlite,
    search_instruments, validate_and_save_instruments_to_sqlite, InstrumentMasterDiff,
    InstrumentParseReport, InstrumentRefreshGuard, InstrumentSearchQuery,
};
pub use kite_cli::{
    CommandOutput, CommandRunner, KiteCliAdapter, KiteCliDoctorReport, LedgerPolicyBlockRecorder,
    PolicyBlockRecorder, SystemCommandRunner,
};
pub use kite_connect::{explain_kite_rejection, KiteConnectAdapter};
pub use kite_ws::{
    is_us_dst_date, is_within_market_hours_ist, market_hours_status_ist, parse_kite_binary_frame,
    parse_kite_ws_text_postback, BinaryFrameResult, FeedHealth, MarketCalendar, MarketHoursStatus,
    SpecialSession, StalenessTracker, SubscriptionAllocation, SubscriptionAllocator,
    SubscriptionPriority, TickFreshness, WsPostbackBuffer, WsTextPostback,
};
pub use net::{
    decode_sntp_measurement, decode_sntp_transmit_utc, encode_sntp_server_reply,
    encode_sntp_server_reply_for_request, fetch_egress_ip, parse_oauth_callback_target,
    parse_oauth_callback_target_with_state, CurlHttpTransport, OAuthCallbackListener,
    SntpClockClient, SntpMeasurement, MAX_SNTP_ROUND_TRIP_DELAY_MS,
};
pub use premarket::{
    run_premarket_checks, CheckStatus, PreMarketCheckItem, PreMarketInputs, PreMarketReport,
    PreMarketVerdict, MAX_CLOCK_MEASUREMENT_AGE_SECS, MAX_MARGIN_SNAPSHOT_AGE_SECS,
    UNCONFIRMED_SESSION_WARN_HORIZON_DAYS,
};
pub use session::{
    compute_kite_checksum, compute_next_ist_expiry, generate_oauth_state, ist_offset,
    parse_ist_hhmm, KiteSessionManager, KITE_API_BASE_URL, KITE_LOGIN_BASE_URL,
};
