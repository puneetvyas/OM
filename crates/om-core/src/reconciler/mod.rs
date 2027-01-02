//! Bringing the ledger into line with the broker (`ADR-09`, `ADR-10`, `ADR-13`).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `cycle` | One full reconciliation: read the broker, then run each step in order |
//! | `merge` | The only code that writes broker order and trade news into the ledger |
//! | `positions` | Comparing ledger fills with broker positions (`STP-4`) |
//! | `report` | What a reconciliation found |
//!
//! Live updates between reconciliations go through the same `merge` code, so an order ends in the
//! same state whether its fill arrived by WebSocket, from the Paper Engine or in a later read.

mod accepted;
mod cycle;
mod eod;
mod merge;
mod positions;
mod report;

pub(crate) use accepted::AcceptedDifferences;
pub(crate) use cycle::{
    position_scope, reconcile, ReconcileContext, ReconcileError, ReconciledState,
};
pub(crate) use eod::OrderDay;
pub(crate) use merge::{KnownOrders, Merge, MergeFindings};
pub(crate) use positions::start_of_ist_day;

pub use merge::apply_broker_snapshot_to_order;
pub use positions::{detect_position_mismatches, PositionMismatch};
pub use report::{FillShortfallSummary, ReconciliationReport};
