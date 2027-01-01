//! Market data: what is known about instruments and their latest prices.
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `contracts` | Contract multipliers, in one table |
//! | `instruments` | Immutable daily instrument master and its lookups |
//! | `hub` | Latest ticks, freshness, subscriptions and order postbacks shared between threads |
//! | `candles` | One-minute bars built from live ticks |
//! | `kite_feed` | Kite WebSocket connection, reconnects and subscriptions |

mod candles;
mod contracts;
mod hub;
mod instruments;
mod kite_feed;

pub use contracts::default_contract_multiplier;
pub use hub::{BinaryIngestSummary, MarketHub, QuoteSnapshot, TickObserver};
pub use instruments::InstrumentMaster;
pub use kite_feed::{
    next_ws_backoff, KiteWsDriver, KITE_WS_URL, WS_READ_TIMEOUT_SECS, WS_STABLE_SESSION_SECS,
};
