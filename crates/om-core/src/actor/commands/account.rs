//! Session, health and portfolio queries.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::clock::Now;
use crate::history_sink::OffPathHistorySink;
use crate::ipc::exit_codes;
use crate::reconciler::ReconcileError;
use om_broker::{run_premarket_checks, PreMarketInputs, PreMarketReport};
use serde_json::json;

impl AccountRuntime<'_> {
    pub(super) fn session_status(&self) -> CommandResult {
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "adapter_kind": self.adapter.kind(),
            "session": self.adapter.session_info(Now::read().utc),
            "executor_recovered": self.executor.is_recovered(),
        }))
    }

    /// Ending a session means deleting a token in the Keychain, which arrives with live login in
    /// a later phase. Saying "logged out" before then would leave a session open unnoticed.
    pub(super) fn session_logout(&self) -> CommandResult {
        Err(CommandError::new(
            exit_codes::INVALID_INPUT,
            "LOGOUT_NOT_AVAILABLE",
            "om-core does not manage broker sessions yet, so nothing was logged out",
        ))
    }

    pub(super) fn premarket(&mut self) -> CommandResult {
        Ok(json!(self.premarket_report()))
    }

    fn premarket_report(&mut self) -> PreMarketReport {
        let margins = self.view.read_margins(self.adapter);
        let now = Now::read();
        run_premarket_checks(&PreMarketInputs {
            now_utc: now.utc,
            mode: self.cfg.mode,
            config: self.config_mgr.active(),
            session: &self.adapter.session_info(now.utc),
            observed_egress_ip: self.cfg.observed_egress_ip.as_deref(),
            registered_static_ips: &self.cfg.registered_static_ips,
            clock_measurement: self.cfg.clock_measurement,
            instrument_master_valid_date: self.hub.instruments().valid_date(),
            instrument_diff: None,
            instrument_conflicting_duplicates: &[],
            calendar: Some(&self.cfg.calendar),
            feed_healthy: self.hub.is_feed_healthy(now.utc, now.mono),
            margins: margins.as_ref(),
        })
    }

    pub(super) fn doctor(&mut self) -> CommandResult {
        let premarket = self.premarket_report();
        let audit_chain = match self.ledger.verify_audit_chain() {
            Ok(v) => json!({
                "ok": true,
                "entries_checked": v.entries_checked,
                "latest_seq": v.latest_seq,
            }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        let now = Now::read();
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "is_halted": self.is_halted(),
            "executor_recovered": self.executor.is_recovered(),
            "instruments_loaded": self.hub.instruments().len(),
            "premarket": premarket,
            "audit_chain": audit_chain,
            "feed_health": self.hub.feed_health(now.utc, now.mono),
            "stale_token_count": self.hub.stale_tokens(now.utc, now.mono).len(),
            "unsubscribed_over_limit": self.hub.unsubscribed_over_limit(),
            "queue_stats": self.executor.queue_stats(now.mono),
            "history_sink": self.history_sink.as_deref().map(OffPathHistorySink::health),
            "last_reconciliation": self.last_reconciliation,
            "last_reconcile_error": self.last_reconcile_error,
            "broker_degraded_reason": self.adapter.degraded_reason(),
            "recent_warnings": self.recent_warnings,
        }))
    }

    pub(super) fn positions(&mut self) -> CommandResult {
        let read = self
            .read_positions()
            .map_err(|e| CommandError::broker("POSITIONS_FETCH_FAILED", &e))?;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "net": read.positions.net,
            "day": read.positions.day,
            "unsupported_count": read.unsupported.len(),
        }))
    }

    pub(super) fn holdings(&mut self) -> CommandResult {
        let read = self
            .view
            .read_holdings(self.adapter)
            .map_err(|e| CommandError::broker("HOLDINGS_FETCH_FAILED", &e))?;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "holdings": read.items,
            "unsupported_count": read.unsupported.len(),
        }))
    }

    pub(super) fn funds(&mut self) -> CommandResult {
        let margins = self
            .view
            .read_margins(self.adapter)
            .map_err(|e| CommandError::broker("FUNDS_FETCH_FAILED", &e))?;
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "margins": margins,
        }))
    }

    pub(super) fn reconcile_now(&mut self) -> CommandResult {
        match self.reconcile(false) {
            Ok(report) => Ok(json!(report)),
            Err(e @ ReconcileError::Interrupted) => Err(CommandError::new(
                exit_codes::BLOCKED,
                "HALT_REQUESTED",
                e.to_string(),
            )),
            Err(ReconcileError::Failed(e)) => Err(CommandError::new(
                exit_codes::INFRA_ERROR,
                "RECONCILE_FAILED",
                e,
            )),
        }
    }
}
