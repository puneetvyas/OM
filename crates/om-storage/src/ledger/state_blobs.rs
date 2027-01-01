//! Durable risk decisions, policy blocks, and Migration 003 JSON state blobs.

use super::{Ledger, RiskConfigStateRow, RiskDecisionRecord, StorageError, WriteOutcome};
use crate::audit;
use chrono::{DateTime, Utc};
use om_domain::TradingMode;
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

impl Ledger {
    /// First decision, including a warning or refusal. A later modify must never redefine
    /// the original placement associated with a request ID.
    pub fn load_initial_decision_snapshot(
        &self,
        internal_id: Uuid,
    ) -> Result<Option<String>, StorageError> {
        Ok(self.conn.query_row(
            "SELECT snapshot_json FROM risk_decisions WHERE internal_id = ?1 ORDER BY rowid ASC LIMIT 1",
            [internal_id.to_string()], |r| r.get(0),
        ).optional()?)
    }

    /// First successful approval, used for restoring queued orders.
    pub fn load_admission_snapshot(
        &self,
        internal_id: Uuid,
    ) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT snapshot_json FROM risk_decisions
                 WHERE internal_id = ?1 AND result = 'PASS' ORDER BY rowid ASC LIMIT 1",
                [internal_id.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Rule results JSON of the most recent risk decision for an order.
    pub fn load_latest_decision_rules(
        &self,
        internal_id: Uuid,
    ) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT rules_json FROM risk_decisions WHERE internal_id = ?1
                 ORDER BY rowid DESC LIMIT 1",
                [internal_id.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Snapshot JSON of the most recent risk decision for an order, which carries the full
    /// evaluated request needed to confirm a draft.
    pub fn load_latest_decision_snapshot(
        &self,
        internal_id: Uuid,
    ) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT snapshot_json FROM risk_decisions WHERE internal_id = ?1
                 ORDER BY rowid DESC LIMIT 1",
                [internal_id.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Persists active & pending next-day risk configuration for an account across restarts (Migration 003).
    pub fn save_risk_config_state(
        &mut self,
        account_id: &str,
        active_risk_json: &str,
        pending_effective_ist_date: Option<&str>,
        pending_risk_json: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO risk_config_state (account_id, active_risk_json, pending_effective_ist_date, pending_risk_json, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id) DO UPDATE SET
                   active_risk_json = excluded.active_risk_json,
                   pending_effective_ist_date = excluded.pending_effective_ist_date,
                   pending_risk_json = excluded.pending_risk_json,
                   updated_utc = excluded.updated_utc",
                params![
                    account_id,
                    active_risk_json,
                    pending_effective_ist_date,
                    pending_risk_json,
                    now_utc.to_rfc3339(),
                ],
            )?;
            let payload = serde_json::json!({
                "account_id": account_id,
                "pending_effective_ist_date": pending_effective_ist_date,
                "has_pending_update": pending_risk_json.is_some(),
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "RISK_CONFIG_SAVED",
                &payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Loads persisted active & pending risk configuration JSON for an account, if present.
    pub fn load_risk_config_state(
        &self,
        account_id: &str,
    ) -> Result<Option<RiskConfigStateRow>, StorageError> {
        let row = self
            .conn
            .query_row(
                "SELECT active_risk_json, pending_effective_ist_date, pending_risk_json
                 FROM risk_config_state WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok(RiskConfigStateRow {
                        active_risk_json: r.get(0)?,
                        pending_effective_ist_date: r.get(1)?,
                        pending_risk_json: r.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Persists durable Flatten session state & close intents for crash recovery (Migration 003).
    #[allow(clippy::too_many_arguments)]
    pub fn save_flatten_session_state(
        &mut self,
        flatten_id: Uuid,
        account_id: &str,
        mode: TradingMode,
        status: &str,
        state_json: &str,
        created_utc: DateTime<Utc>,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO flatten_sessions (flatten_id, account_id, mode, status, state_json, created_utc, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(flatten_id) DO UPDATE SET
                   status = excluded.status,
                   state_json = excluded.state_json,
                   updated_utc = excluded.updated_utc",
                params![
                    flatten_id.to_string(),
                    account_id,
                    mode.as_db_str(),
                    status,
                    state_json,
                    created_utc.to_rfc3339(),
                    now_utc.to_rfc3339(),
                ],
            )?;
            let payload = serde_json::json!({
                "flatten_id": flatten_id.to_string(),
                "account_id": account_id,
                "mode": mode.as_db_str(),
                "status": status,
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "FLATTEN_SESSION_UPDATED",
                &payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Loads persisted Flatten session JSON rows for `account_id` (optionally only non-terminal).
    pub fn load_flatten_sessions_json(
        &self,
        account_id: &str,
        only_active: bool,
    ) -> Result<Vec<String>, StorageError> {
        let sql = if only_active {
            "SELECT state_json FROM flatten_sessions
             WHERE account_id = ?1 AND status != 'Completed'
             ORDER BY created_utc ASC"
        } else {
            "SELECT state_json FROM flatten_sessions
             WHERE account_id = ?1
             ORDER BY created_utc ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([account_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Persists an offline Paper Engine snapshot JSON so order IDs, trades, positions, and cash
    /// survive restarts without resetting sequences (Migration 003).
    pub fn save_paper_snapshot_json(
        &mut self,
        account_id: &str,
        snapshot_json: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        self.ensure_integrity_ok()?;
        self.conn.execute(
            "INSERT INTO paper_snapshots (account_id, snapshot_json, updated_utc)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id) DO UPDATE SET
               snapshot_json = excluded.snapshot_json,
               updated_utc = excluded.updated_utc",
            params![account_id, snapshot_json, now_utc.to_rfc3339()],
        )?;
        Ok(())
    }

    /// Loads a persisted Paper Engine snapshot JSON for `account_id`, if present.
    pub fn load_paper_snapshot_json(
        &self,
        account_id: &str,
    ) -> Result<Option<String>, StorageError> {
        let row = self
            .conn
            .query_row(
                "SELECT snapshot_json FROM paper_snapshots WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row)
    }

    pub fn record_risk_decision(
        &mut self,
        dec: &RiskDecisionRecord,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO risk_decisions (decision_id, internal_id, result, rules_json, snapshot_json, override_note, decided_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    dec.decision_id.to_string(),
                    dec.internal_id.to_string(),
                    dec.result,
                    dec.rules_json,
                    dec.snapshot_json,
                    dec.override_note,
                    dec.decided_utc.to_rfc3339(),
                ],
            )?;
            let payload = serde_json::to_string(dec)?;
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "RISK_DECISION",
                &payload,
                dec.decided_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Records a standalone policy block (such as `ACT-12` on `KiteCliAdapter`) directly in the
    /// HMAC-chained `audit_log` without requiring an existing row in `orders` (R2-INC3).
    pub fn record_policy_block(
        &mut self,
        rule_id: &str,
        detail_json: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let payload = serde_json::json!({
            "rule_id": rule_id,
            "detail": serde_json::from_str::<serde_json::Value>(detail_json)
                .unwrap_or_else(|_| serde_json::Value::String(detail_json.to_string())),
        })
        .to_string();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "POLICY_BLOCK",
                &payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }
}
