//! What one reconciliation found and did.

use super::positions::PositionMismatch;
use chrono::{DateTime, Utc};
use om_domain::Exchange;
use om_risk::HaltReason;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// An order that reports more filled quantity than the trades recorded for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillShortfallSummary {
    pub internal_id: Uuid,
    pub tradingsymbol: String,
    pub filled_quantity: u64,
    pub recorded_fills_qty: u64,
    pub missing_qty: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReconciliationReport {
    pub reconciled_utc: DateTime<Utc>,
    pub recovered_requeued: usize,
    pub recovered_closed_unsent: usize,
    pub recovered_needs_reconciliation: usize,
    pub cold_boot_halted: bool,
    pub matched_unknown_tier1: Vec<Uuid>,
    pub multi_match_tier2: Vec<(Uuid, Vec<String>)>,
    pub heuristic_candidates_tier3: Vec<(Uuid, Vec<String>)>,
    pub escalated_unknowns: Vec<Uuid>,
    pub held_unknown_symbols: Vec<(Exchange, String)>,
    pub pending_replaces_resolved: usize,
    pub cancel_latches_fired: Vec<Uuid>,
    /// Something the broker sent could not be read or saved, in any of this reconciliation's reads.
    /// Never reset: a later read cannot make up for it.
    pub had_fault: bool,
    /// Open orders in the last order list read from the broker. Empty if OM did not use that read.
    pub open_orders_listed: Vec<Uuid>,
    pub external_orders_imported: Vec<String>,
    /// Prior-day open orders absent from today's broker book whose final fill is unverified.
    pub unverified_prior_day_orders: Vec<Uuid>,
    pub fills_recorded: usize,
    pub fill_shortfalls: Vec<FillShortfallSummary>,
    /// Differences seen in two successive reads, including any the operator has accepted.
    pub position_mismatches: Vec<PositionMismatch>,
    pub ws_postbacks_drained: usize,
    pub unsupported_broker_rows: usize,
    pub auto_halt_triggered: Option<HaltReason>,
    pub warnings: Vec<String>,
}

impl ReconciliationReport {
    /// Adds a warning that also makes the reconciliation unfit to settle a modify (`ADR-30`).
    pub(super) fn fault(&mut self, warning: String) {
        self.had_fault = true;
        self.warnings.push(warning);
    }

    pub(super) fn hold_symbol(&mut self, exchange: Exchange, tradingsymbol: &str) {
        let held = (exchange, tradingsymbol.to_string());
        if !self.held_unknown_symbols.contains(&held) {
            self.held_unknown_symbols.push(held);
        }
    }
}
