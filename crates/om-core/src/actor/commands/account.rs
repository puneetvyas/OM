//! Session, health and portfolio queries.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::history_sink::OffPathHistorySink;
use crate::reconciler::ReconcileError;
use om_broker::{run_premarket_checks, PreMarketInputs, PreMarketReport, SessionInfo};
use om_domain::TradingMode;
use om_ipc::exit_codes;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

impl AccountRuntime<'_> {
    /// Returns the trading adapter's authoritative session for readiness checks (`C2-8`).
    ///
    /// In Paper mode, trading uses the offline Paper Engine even when Kite OAuth is not logged in;
    /// the optional Kite market-data session is reported separately as `kite_session`.
    /// In Live mode, the unified Keychain session controller is authoritative.
    fn effective_trading_session(&self, now_utc: chrono::DateTime<chrono::Utc>) -> SessionInfo {
        if self.cfg.mode == TradingMode::Live {
            if let Some(ctl) = self.cfg.session_controller.as_ref() {
                if let Ok(info) = ctl.session_info(&self.cfg.account_id, self.cfg.mode, now_utc) {
                    return info;
                }
            }
        }
        self.adapter.session_info(now_utc)
    }

    fn kite_controller_session(
        &self,
        now_utc: chrono::DateTime<chrono::Utc>,
    ) -> Option<SessionInfo> {
        self.cfg.session_controller.as_ref().and_then(|ctl| {
            ctl.session_info(&self.cfg.account_id, self.cfg.mode, now_utc)
                .ok()
        })
    }

    pub(super) fn session_status(&self) -> CommandResult {
        let now = self.now();
        let last_login_error = self
            .cfg
            .session_controller
            .as_ref()
            .and_then(|ctl| ctl.last_login_error());
        let kite_session = self.kite_controller_session(now.utc);
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "adapter_kind": self.adapter.kind(),
            "session": self.effective_trading_session(now.utc),
            "kite_session": kite_session,
            "last_login_error": last_login_error,
            "executor_recovered": self.executor.is_recovered(),
        }))
    }

    /// Starts non-blocking broker OAuth login when invoked directly on the actor (`ACC-1`, `ADR-15`).
    pub(super) fn session_login(&mut self, timeout_secs: u64) -> CommandResult {
        let Some(ctl) = self.cfg.session_controller.as_ref().cloned() else {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "LOGIN_NOT_CONFIGURED",
                "no broker session controller is configured for this account (store app credentials via `om-core --store-kite-credentials`)",
            ));
        };
        let timeout = Duration::from_secs(timeout_secs.clamp(5, 600));
        let now = self.now().utc;
        let started = ctl
            .start_login(&self.cfg.account_id, self.cfg.mode, timeout, now)
            .map_err(|e| CommandError::broker("SESSION_LOGIN_FAILED", &e))?;
        Ok(json!(started))
    }

    /// Fallback when `SessionLogout` reaches the actor directly (normal calls run off-actor).
    pub(super) fn session_logout(&mut self) -> CommandResult {
        Err(CommandError::new(
            exit_codes::INVALID_INPUT,
            "LOGOUT_NOT_AVAILABLE",
            "no broker session controller is configured for this account, so nothing was logged out",
        ))
    }

    /// Creates an authenticated-encrypted backup of the ledger and signed anchor (`SEC-3`).
    ///
    /// Production daemons configure `BackupServiceConfig` and run backup I/O off-actor; this path
    /// serves direct/in-memory actor callers.
    pub(super) fn create_backup(&mut self, out_path: &str) -> CommandResult {
        let now = self.now().utc;
        let trimmed = out_path.trim();
        if trimmed.is_empty() {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "INVALID_BACKUP_PATH",
                "backup output path must not be empty",
            ));
        }
        let summary = self
            .ledger
            .create_encrypted_backup(
                Path::new(trimmed),
                self.cfg.protected_home_dir.as_deref(),
                now,
            )
            .map_err(|e| {
                CommandError::new(
                    exit_codes::INFRA_ERROR,
                    "BACKUP_FAILED",
                    format!("encrypted backup failed: {e}"),
                )
            })?;
        Ok(json!(summary))
    }

    /// Decrypts and verifies an encrypted ledger backup archive without modifying the live ledger (`SEC-3`).
    pub(super) fn verify_backup(&self, path: &str) -> CommandResult {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "INVALID_BACKUP_PATH",
                "backup path must not be empty",
            ));
        }
        let verification = self
            .ledger
            .verify_encrypted_backup_file(Path::new(trimmed))
            .map_err(|e| {
                CommandError::new(
                    exit_codes::INFRA_ERROR,
                    "BACKUP_VERIFY_FAILED",
                    format!("encrypted backup verification failed: {e}"),
                )
            })?;
        Ok(json!(verification))
    }

    pub(super) fn premarket(&mut self) -> CommandResult {
        Ok(json!(self.premarket_report()))
    }

    fn premarket_report(&mut self) -> PreMarketReport {
        let now = self.now();
        let margins = self.view.read_margins(self.adapter, now.utc);
        let master = self.hub.instruments();
        let session = self.effective_trading_session(now.utc);
        run_premarket_checks(&PreMarketInputs {
            now_utc: now.utc,
            mode: self.cfg.mode,
            config: self.config_mgr.active(),
            session: &session,
            observed_egress_ip: self.cfg.observed_egress_ip.as_deref(),
            registered_static_ips: &self.cfg.registered_static_ips,
            clock_measurement: self.cfg.clock_measurement,
            instrument_master_valid_date: master.valid_date(),
            instrument_diff: master.last_diff(),
            instrument_conflicting_duplicates: master.conflicting_duplicates(),
            calendar: Some(&self.cfg.calendar),
            feed_healthy: self.hub.is_feed_healthy(now.utc, now.mono),
            margins: margins.as_ref(),
        })
    }

    pub(super) fn doctor(&mut self) -> CommandResult {
        self.check_idle_lock();
        let premarket = self.premarket_report();
        let audit_chain = match self.ledger.verify_audit_chain() {
            Ok(v) => json!({
                "ok": true,
                "entries_checked": v.entries_checked,
                "latest_seq": v.latest_seq,
            }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        let now = self.now();
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "is_halted": self.is_halted(),
            "trading_lock": self.trading_lock.status(),
            "executor_recovered": self.executor.is_recovered(),
            "instruments_loaded": self.hub.instruments().len(),
            "accepted_differences_count": self.accepted_differences.len(),
            "unverified_prior_day_orders": self.last_reconciliation.unverified_prior_day_orders,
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
        let now = self.now();
        let margins = self
            .view
            .read_margins(self.adapter, now.utc)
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
