//! Talking to a broker, and everything that is specific to Zerodha.
//!
//! [`BrokerAdapter`] is the contract the rest of OM depends on. Code outside this crate never sees
//! a Kite field name or status.
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `adapter` | The broker contract, its requests, replies and errors |
//! | `kite_connect` | Kite Connect REST adapter (`ADR-01`) |
//! | `kite_cli` | Adapter over Zerodha's `kite` program, never used for automated orders (`ACT-12`) |
//! | `kite_rows` | Kite order rows and postbacks: JSON to OM types |
//! | `kite_ws` | Kite price frames: bytes to ticks |
//! | `session` | Login, token expiry and credentials (`ACC-1`, `ACC-2`) |
//! | `oauth_callback` | Local page that receives the login redirect |
//! | `instruments` | Reading, checking and searching the daily instrument list (`MKT-1`) |
//! | `market_hours` | Holidays, special sessions and trading hours |
//! | `staleness` | Whether prices and the feed are recent enough (`MKT-5`) |
//! | `subscriptions` | Which instruments get a WebSocket slot |
//! | `premarket` | The seven checks before trading starts (`ACC-3`) |
//! | `sntp` | Clock error (`NFR-8`) |
//! | `http`, `process` | `curl` transport, and stopping helper programs |

pub mod adapter;
pub mod http;
pub mod instruments;
pub mod kite_cli;
pub mod kite_connect;
pub mod kite_rows;
pub mod kite_ws;
pub mod market_hours;
pub mod oauth_callback;
pub mod premarket;
mod process;
pub mod session;
pub mod sntp;
pub mod staleness;
pub mod subscriptions;

pub use adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerExecutionUpdate, BrokerTradeSnapshot,
    CancelOrderRequest, FetchBatch, HoldingSnapshot, HttpMethod, HttpRequest, HttpResponse,
    HttpTransport, HttpTransportError, MarginQuery, MarginsSnapshot, MarketTick,
    ModifyOrderRequest, MutationFailure, OrderMutationAck, PlaceOrderAck, PlaceOrderRequest,
    PositionEntry, PositionsFetchResult, PositionsSnapshot, QuoteDepthLevel, SegmentMargin,
    SessionInfo, SessionState, TickMode, UnsupportedBrokerRow,
};
pub use http::{fetch_egress_ip, CurlHttpTransport};
pub use instruments::{
    diff_instrument_masters, is_instrument_master_fresh, parse_kite_instruments_csv,
    save_instruments, search_instruments, validate_and_save_instruments, InstrumentMasterDiff,
    InstrumentParseReport, InstrumentRefreshGuard, InstrumentSearchQuery,
};
pub use kite_cli::{
    CommandOutput, CommandRunner, KiteCliAdapter, KiteCliDoctorReport, LedgerPolicyBlockRecorder,
    PolicyBlockRecorder, SystemCommandRunner,
};
pub use kite_connect::{explain_kite_rejection, KiteConnectAdapter};
pub use kite_rows::{parse_kite_ws_text_postback, WsTextPostback};
pub use kite_ws::{parse_kite_binary_frame, BinaryFrameResult};
pub use market_hours::{
    is_us_dst_date, is_within_market_hours_ist, market_hours_status_ist, MarketCalendar,
    MarketHoursStatus, SpecialSession,
};
pub use oauth_callback::{
    parse_oauth_callback_target, parse_oauth_callback_target_with_state, OAuthCallbackListener,
};
pub use premarket::{
    run_premarket_checks, CheckStatus, PreMarketCheckItem, PreMarketInputs, PreMarketReport,
    PreMarketVerdict, MAX_CLOCK_MEASUREMENT_AGE_SECS, MAX_MARGIN_SNAPSHOT_AGE_SECS,
    UNCONFIRMED_SESSION_WARN_HORIZON_DAYS,
};
pub use session::{
    compute_kite_checksum, compute_next_ist_expiry, generate_oauth_state, ist_offset,
    parse_ist_hhmm, ExchangedKiteSession, KiteSessionManager, KITE_API_BASE_URL,
    KITE_LOGIN_BASE_URL,
};
pub use sntp::{
    decode_sntp_measurement, decode_sntp_transmit_utc, encode_sntp_server_reply,
    encode_sntp_server_reply_for_request, SntpClockClient, SntpMeasurement,
    MAX_SNTP_ROUND_TRIP_DELAY_MS,
};
pub use staleness::{FeedHealth, StalenessTracker, TickFreshness};
pub use subscriptions::{
    SubscriptionAllocation, SubscriptionAllocator, SubscriptionPriority, WsPostbackBuffer,
};
