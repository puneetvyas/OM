//! Analytical market history contract, domain semantics, in-memory store, and shared contract
//! test suite (`ADR-23`).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `store` | Storage-agnostic [`MarketHistoryStore`] trait, domain records, errors, and semantics |
//! | `memory` | Reference [`InMemoryMarketHistoryStore`] for tests, dev, and fault-injection drills |
//! | `contract_tests` | Reusable contract suite run against both in-memory and concrete adapters |
//!
//! # Architectural Guardrails (`ADR-23`)
//! - Zero DuckDB or Parquet types cross this crate boundary.
//! - Transactional state (orders, fills, risk decisions, audit chain) lives exclusively in
//!   `om-storage` (SQLite); this crate covers analytical ticks and OHLCV candles only.
//! - Live execution and tick fan-out MUST never block on this store; callers write off-path.
//! - Production services select a backend explicitly via [`HistoryBackendKind`] and never
//!   silently fall back to [`HistoryBackendKind::InMemory`].

pub mod contract_tests;
pub mod memory;
pub mod store;

pub use memory::InMemoryMarketHistoryStore;
pub use store::{
    ist_trading_date, normalize_utc_micros, CandleInterval, CandleQuery, CandleRecord,
    CandleWriteResult, HistoryBackendKind, HistoryDurability, MarketHistoryError,
    MarketHistoryHealth, MarketHistoryStore, PruneResult, RetentionPolicy, TickQuery, TickRecord,
    TickWriteResult, TimeRange,
};
