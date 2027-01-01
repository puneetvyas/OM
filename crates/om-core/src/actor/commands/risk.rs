//! Risk status, Halt, Resume, Trading Lock and Flatten.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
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
    pub(super) fn risk_status(&mut self) -> CommandResult {
        self.check_idle_lock();
        let account = self.ledger.get_account(&self.cfg.account_id)?;
        let lock = self.trading_lock.status();
        let now = self.now();
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "is_halted": self.is_halted(),
            "halt_reason": account.as_ref().and_then(|a| a.halt_reason.clone()),
            "is_locked": lock.is_locked,
            "lock_reason": lock.lock_reason,
            "locked_utc": lock.locked_utc,
            "idle_lock_timeout_secs": lock.idle_lock_timeout_secs,
            "bod_capital": account.as_ref().map(|a| a.bod_capital),
            "active_risk_config": self.config_mgr.active().risk,
            "pending_next_day_risk_update": self.config_mgr.pending_next_day(),
            "queue_stats": self.executor.queue_stats(now.mono),
            "held_unknown_symbols": self.held_unknown_symbols,
            "accepted_differences": self.accepted_differences,
            "consecutive_rejects": self.reject_tracker.count(),
            "active_flatten_sessions": self.flatten_sessions,
            "flatten_error": self.flatten_error,
            "last_reconcile_error": self.last_reconcile_error,
            "broker_degraded_reason": self.adapter.degraded_reason(),
        }))
    }

    /// Checks whether the trading lock (`SEC-2`) blocks new order submissions or edits.
    /// When unlocked, refreshes the monotonic idle timer.
    pub(super) fn ensure_trading_unlocked(&mut self) -> Result<(), CommandError> {
        self.check_idle_lock();
        if self.trading_lock.is_locked() {
            let reason = self
                .trading_lock
                .reason()
                .unwrap_or("trading is locked after inactivity");
            return Err(CommandError::new(
                exit_codes::BLOCKED,
                "TRADING_LOCKED",
                format!(
                    "trading is locked ({reason}); run `tt risk unlock --confirm --note \"...\"` to resume order entry (Halt, Cancel, Flatten and reads remain active)"
                ),
            ));
        }
        self.trading_lock.touch(self.now().mono);
        Ok(())
    }

    pub(super) fn lock_trading(&mut self, note: Option<String>) -> CommandResult {
        let now = self.now();
        self.trading_lock.lock_manual(note, now.utc);
        let status = self.trading_lock.status();
        let reason = status
            .lock_reason
            .clone()
            .unwrap_or_else(|| "manual lock".into());
        // Withdraw any queued Entry orders waiting in the rate-limit queue (`X1-6`).
        let withdrawn =
            self.executor
                .withdraw_queued_entries_on_lock(&mut self.ledger, &reason, now.utc);
        for ord in &withdrawn {
            self.known_orders.record(ord);
        }
        // Mark dirty BEFORE attempting persistence so if the write fails, `check_idle_lock`
        // retries persisting the manual lock on subsequent ticks (`C3-1`).
        self.trading_lock_dirty = true;
        // Persist the lock durably in ONE atomic transaction with its audit event (`X1-5`, `X2-4`).
        let outcome = self.ledger.save_trading_lock_state(
            &self.cfg.account_id,
            self.cfg.mode,
            true,
            status.lock_reason.as_deref(),
            status.locked_utc,
            Some(&reason),
            now.utc,
        )?;
        self.trading_lock_dirty = false;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "trading_lock": status,
            "withdrawn_queued_orders": withdrawn.len(),
            "write_outcome": format!("{outcome:?}"),
        }))
    }

    pub(super) fn unlock_trading(&mut self, confirm: bool, note: &str) -> CommandResult {
        self.check_idle_lock();
        if note.trim().is_empty() {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "UNLOCK_NOTE_REQUIRED",
                "unlocking trading requires a non-empty --note for the audit log",
            ));
        }
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "unlock",
                "confirm_required": true,
                "note": note,
                "currently_locked": self.trading_lock.is_locked(),
                "lock_reason": self.trading_lock.reason(),
            }));
        }
        let now = self.now();
        // Persist unlocked row + audited note in ONE atomic transaction, then update memory
        // immediately after commit (zero split-brain window, `X2-4`).
        let outcome = self.ledger.save_trading_lock_state(
            &self.cfg.account_id,
            self.cfg.mode,
            false,
            None,
            None,
            Some(note),
            now.utc,
        )?;
        self.trading_lock.unlock(now.mono);
        self.trading_lock_dirty = false;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "unlocked": true,
            "note": note,
            "trading_lock": self.trading_lock.status(),
            "write_outcome": format!("{outcome:?}"),
        }))
    }

    pub(super) fn manual_halt(&mut self, note: Option<String>) -> CommandResult {
        Ok(json!(self.halt(HaltReason::ManualOperator { note })))
    }

    /// Resumes trading. Position differences in the latest reconciliation are accepted atomically
    /// in the same SQLite transaction (`C1-15`, `X1-2`), scoped to today's IST trading date.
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
        let now = self.now();
        let today_ist = self.today_ist_date(now);
        let next_diffs: BTreeMap<String, i64> = accepted
            .iter()
            .map(|m| (m.instrument.clone(), m.difference()))
            .collect();
        let outcome = HaltController::resume_from_halt_with_accepted_diffs(
            &mut self.ledger,
            &self.cfg.account_id,
            self.cfg.mode,
            &next_diffs,
            &today_ist,
            true,
            note,
            now.utc,
        )
        .map_err(|e| stop_error("RESUME_FAILED", &e))?;
        self.accepted_differences = next_diffs;
        self.accepted_differences_date = today_ist;
        self.accepted_differences_dirty = false;
        self.trading_lock.touch(now.mono);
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
