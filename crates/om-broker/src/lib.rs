pub mod adapter;
pub mod instruments;
pub mod kite_cli;
pub mod kite_connect;
pub mod kite_ws;
pub mod premarket;
pub mod session;

pub use adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    HoldingSnapshot, HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
    MarginsSnapshot, MarketTick, ModifyOrderRequest, PlaceOrderAck, PlaceOrderRequest,
    PositionEntry, PositionsSnapshot, QuoteDepthLevel, SegmentMargin, SessionInfo, SessionState,
    TickMode,
};
pub use instruments::{
    diff_instrument_masters, is_instrument_master_fresh, latest_instrument_valid_date,
    load_instruments_from_sqlite, parse_kite_instruments_csv, save_instruments_to_sqlite,
    search_instruments, InstrumentMasterDiff, InstrumentParseReport, InstrumentSearchQuery,
};
pub use kite_cli::{
    CommandOutput, CommandRunner, KiteCliAdapter, KiteCliDoctorReport, SystemCommandRunner,
};
pub use kite_connect::{explain_kite_rejection, KiteConnectAdapter};
pub use kite_ws::{
    is_within_market_hours_ist, parse_kite_binary_frame, parse_kite_order_value,
    parse_kite_ws_text_postback, StalenessTracker, SubscriptionAllocation, SubscriptionAllocator,
    SubscriptionPriority, WsPostbackBuffer,
};
pub use premarket::{
    run_premarket_checks, CheckStatus, PreMarketCheckItem, PreMarketInputs, PreMarketReport,
    PreMarketVerdict,
};
pub use session::{
    compute_kite_checksum, compute_next_ist_expiry, ist_offset, parse_ist_hhmm, KiteSessionManager,
    KITE_API_BASE_URL, KITE_LOGIN_BASE_URL,
};
