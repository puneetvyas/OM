//! Types and rules shared by every other crate. Nothing here does I/O or knows about Zerodha.
//!
//! | Module | Contents |
//! | --- | --- |
//! | [`money`] | [`Money`] and [`Price`], exact decimals. Floats are never used |
//! | [`instrument`] | Exchanges, products, order types and instrument changes between days |
//! | [`order`] | [`Order`] and its ten-state lifecycle. [`Order::apply`] is the only way to change state |
//! | [`reconcile`] | Matching an order whose reply was lost with the broker's order book |
//! | [`tag`] | The client tag sent with each order, which makes that matching possible |
//! | [`config`] | Risk, broker and operations settings, and which changes may apply the same day |
//!
//! Start with [`order`]: most other rules exist to keep an order in a correct state.

pub mod config;
pub mod instrument;
pub mod money;
pub mod order;
pub mod reconcile;
pub mod tag;

pub use config::{
    LimitChangeEffect, OmConfig, RestrictedTimeWindow, RiskConfig, ZerodhaLimitsConfig,
    MAX_TIMER_SECS,
};
pub use instrument::{Exchange, Instrument, InstrumentDiff, OrderType, Product, Side, Validity};
pub use money::{Money, Price};
pub use order::{
    InFlightOps, MarketProtection, Order, OrderEvent, OrderSource, OrderState, PendingReplace,
    ReplaceTerms, TradingMode, TransitionError, TransitionOutcome, UnknownResolutionSource,
};
pub use reconcile::{
    is_protective_stop, map_broker_status, reconcile_unknown_order, BrokerOrderSnapshot,
    BrokerOrderStatus, MappedBrokerState, ReconcileMatch,
};
pub use tag::{ClientTag, OrderRole, TagError};
