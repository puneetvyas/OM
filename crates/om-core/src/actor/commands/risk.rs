//! Risk status, Halt, Resume and Flatten.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::clock::Now;
use crate::exit_code::exit_code_for_stop_error;
use om_domain::{Exchange, Price};
use om_ipc::exit_codes;
use om_risk::{FlattenPricing, FlattenTarget, HaltController, HaltReason, StopControlError};
use serde_json::json;
use std::collections::BTreeMap;

fn stop_error(code: &'static str, error: &StopControlError) -> CommandError {
    CommandError::new(exit_code_for_stop_error(error), code, error.to_string())
}

impl AccountRuntime<'_> {
    pub(super) fn risk_status(&self) -> CommandResult {
        let account = self.ledger.get_account(&self.cfg.account_id)?;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "is_halted": self.is_halted(),
            "halt_reason": account.as_ref().and_then(|a| a.halt_reason.clone()),
            "bod_capital": account.as_ref().map(|a| a.bod_capital),
            "active_risk_config": self.config_mgr.active().risk,
            "pending_next_day_risk_update": self.config_mgr.pending_next_day(),
            "queue_stats": self.executor.queue_stats(Now::read().mono),
            "held_unknown_symbols": self.held_unknown_symbols,
            "consecutive_rejects": self.reject_tracker.count(),
            "active_flatten_sessions": self.flatten_sessions,
            "flatten_error": self.flatten_error,
            "last_reconcile_error": self.last_reconcile_error,
            "broker_degraded_reason": self.adapter.degraded_reason(),
        }))
    }

    pub(super) fn manual_halt(&mut self, note: Option<String>) -> CommandResult {
        Ok(json!(self.halt(HaltReason::ManualOperator { note })))
    }

    /// Resumes trading. Position differences in the latest reconciliation are accepted with it;
    /// otherwise the next one would halt the account again for the same reason.
    pub(super) fn resume(&mut self, confirm: bool, note: &str) -> CommandResult {
        let accepted = &self.last_reconciliation.position_mismatches;
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "resume",
                "confirm_required": true,
                "note": note,
                "position_mismatches_to_accept": accepted,
            }));
        }
        let accepted = accepted.clone();
        let outcome = HaltController::resume_from_halt(
            &mut self.ledger,
            &self.cfg.account_id,
            true,
            note,
            Now::read().utc,
        )
        .map_err(|e| stop_error("RESUME_FAILED", &e))?;
        self.accepted_differences = accepted
            .iter()
            .map(|m| (m.instrument.clone(), m.difference()))
            .collect();
        Ok(json!({
            "account_id": self.cfg.account_id,
            "resumed": true,
            "note": note,
            "position_mismatches_accepted": accepted,
            "write_outcome": format!("{outcome:?}"),
        }))
    }

    pub(super) fn flatten(
        &mut self,
        confirm: bool,
        note: Option<String>,
        symbols: Option<Vec<(Exchange, String)>>,
        limit_prices: Option<BTreeMap<String, Price>>,
    ) -> CommandResult {
        let target = match symbols {
            Some(list) if !list.is_empty() => FlattenTarget::SelectedSymbols(list),
            _ => FlattenTarget::AllPositions,
        };
        let pricing = match limit_prices {
            Some(prices) if !prices.is_empty() => FlattenPricing::BoundedLimit {
                prices,
                operator_note: note.unwrap_or_default(),
            },
            _ => FlattenPricing::default(),
        };
        // Checked before anything is halted or cancelled.
        if matches!(&pricing, FlattenPricing::BoundedLimit { operator_note, .. } if operator_note.trim().is_empty())
        {
            return Err(stop_error(
                "FLATTEN_INITIATE_FAILED",
                &StopControlError::MissingBoundedLimitNote,
            ));
        }
        self.read_positions().map_err(|e| {
            CommandError::new(
                exit_codes::INFRA_ERROR,
                "POSITIONS_UNAVAILABLE",
                format!("cannot flatten without current positions: {e}"),
            )
        })?;
        if !confirm {
            let to_close: Vec<_> = self
                .view
                .positions()
                .iter()
                .filter(|p| target.would_close(p))
                .collect();
            return Ok(json!({
                "preview": true,
                "action": "flatten",
                "confirm_required": true,
                "target": target,
                "positions_to_close": to_close,
            }));
        }
        let (session, submitted) = self
            .start_flatten(target, pricing)
            .map_err(|e| stop_error("FLATTEN_INITIATE_FAILED", &e))?;
        Ok(json!({
            "flatten_id": session.flatten_id,
            "status": session.status,
            "legs": session.legs,
            "queued_legs": submitted.as_ref().map(|s| &s.queued_legs),
            "blocked_or_warn_legs": submitted.as_ref().map(|s| &s.blocked_or_warn_legs),
            "still_waiting_legs": submitted.as_ref().map(|s| &s.still_waiting_legs),
            "flatten_error": self.flatten_error,
        }))
    }
}
