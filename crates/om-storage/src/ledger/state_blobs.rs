//! Durable risk decisions, policy blocks, and Migration 003 JSON state blobs.

use super::{
    Ledger, RiskConfigStateRow, RiskDecisionRecord, StorageError, TradingLockStateRow, WriteOutcome,
};
use crate::audit;
use chrono::{DateTime, Utc};
use om_domain::TradingMode;
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeMap;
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
             WHERE account_id = ?1 AND status NOT IN ('Completed', 'Abandoned')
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

    /// Marks every non-terminal Flatten session as `Abandoned` during disaster-recovery restore
    /// so an interrupted pre-backup Flatten can never auto-resume and close new positions (`C2-7`).
    pub fn abandon_active_flatten_sessions_for_disaster_recovery(
        &mut self,
        now_utc: DateTime<Utc>,
    ) -> Result<usize, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<(usize, Option<audit::AuditEntry>), StorageError> {
            let tx = self.conn.transaction()?;
            let mut ids = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT flatten_id FROM flatten_sessions
                     WHERE status NOT IN ('Completed', 'Abandoned')",
                )?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for row in rows {
                    ids.push(row?);
                }
            }
            if ids.is_empty() {
                tx.commit()?;
                return Ok((0, None));
            }
            let updated = tx.execute(
                "UPDATE flatten_sessions
                 SET status = 'Abandoned', updated_utc = ?1
                 WHERE status NOT IN ('Completed', 'Abandoned')",
                params![now_utc.to_rfc3339()],
            )?;
            let payload = serde_json::json!({
                "abandoned_flatten_ids": ids,
                "reason": "disaster_recovery_restore",
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "DISASTER_RECOVERY_FLATTEN_ABANDONED",
                &payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok((updated, Some(entry)))
        })();
        let (count, maybe_entry) = self.mark_integrity_failed_if_audit_err(res)?;
        if let Some(entry) = maybe_entry {
            self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
            let _ = self.persist_anchor_nonfatal(&entry, anchor_policy);
        }
        Ok(count)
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
    /// HMAC-chained `audit_log` without requiring an existing row in `orders`.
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

    /// Persists operator-accepted intraday position differences scoped to `ist_date` (Migration 005).
    ///
    /// Replaces the account+mode's accepted set atomically in one transaction with an audit entry.
    pub fn save_accepted_position_diffs(
        &mut self,
        account_id: &str,
        mode: TradingMode,
        diffs: &BTreeMap<String, i64>,
        ist_date: &str,
        note: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            write_accepted_diffs_tx(&tx, account_id, mode, diffs, ist_date, note, now_utc)?;
            let payload = serde_json::json!({
                "account_id": account_id,
                "mode": mode.as_db_str(),
                "ist_date": ist_date,
                "accepted_diffs": diffs,
                "note": note,
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "ACCEPTED_DIFFS_SAVED",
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

    /// Clears account Halt AND persists the IST-date-scoped accepted position differences in ONE
    /// atomic SQLite transaction + audit entry (`STP-5`, `ADR-25`). A write failure leaves the
    /// account halted.
    pub fn resume_account_with_accepted_diffs(
        &mut self,
        account_id: &str,
        mode: TradingMode,
        diffs: &BTreeMap<String, i64>,
        ist_date: &str,
        operator_note: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            let changed = tx.execute(
                "UPDATE accounts SET is_halted = 0, halt_reason = ?1, updated_utc = ?2 WHERE account_id = ?3",
                params![operator_note, now_utc.to_rfc3339(), account_id],
            )?;
            if changed == 0 {
                return Err(StorageError::AccountNotFound(account_id.to_string()));
            }
            write_accepted_diffs_tx(
                &tx,
                account_id,
                mode,
                diffs,
                ist_date,
                operator_note,
                now_utc,
            )?;
            let payload = serde_json::json!({
                "account_id": account_id,
                "mode": mode.as_db_str(),
                "is_halted": false,
                "reason": operator_note,
                "ist_date": ist_date,
                "accepted_diffs": diffs,
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "RISK_RESUME",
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

    /// Loads operator-accepted intraday position differences for `(account_id, mode)` matching
    /// `today_ist_date`. Earlier dates are ignored so stale acceptances never mask a new mismatch.
    pub fn load_accepted_position_diffs(
        &self,
        account_id: &str,
        mode: TradingMode,
        today_ist_date: &str,
    ) -> Result<BTreeMap<String, i64>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT instrument, accepted_diff
             FROM accepted_position_diffs
             WHERE account_id = ?1 AND mode = ?2 AND ist_date = ?3
             ORDER BY instrument ASC",
        )?;
        let rows = stmt.query_map(params![account_id, mode.as_db_str(), today_ist_date], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (inst, diff) = row?;
            out.insert(inst, diff);
        }
        Ok(out)
    }

    /// Persists durable trading lock state (`SEC-2`, Migration 005) atomically with an audit row
    /// containing the operator note (single transaction, `X2-4`).
    #[allow(clippy::too_many_arguments)]
    pub fn save_trading_lock_state(
        &mut self,
        account_id: &str,
        mode: TradingMode,
        is_locked: bool,
        reason: Option<&str>,
        locked_utc: Option<DateTime<Utc>>,
        operator_note: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO trading_lock_state (account_id, mode, is_locked, reason, locked_utc, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(account_id, mode) DO UPDATE SET
                   is_locked = excluded.is_locked,
                   reason = excluded.reason,
                   locked_utc = excluded.locked_utc,
                   updated_utc = excluded.updated_utc",
                params![
                    account_id,
                    mode.as_db_str(),
                    i32::from(is_locked),
                    reason,
                    locked_utc.map(|t| t.to_rfc3339()),
                    now_utc.to_rfc3339(),
                ],
            )?;
            let payload = serde_json::json!({
                "account_id": account_id,
                "mode": mode.as_db_str(),
                "is_locked": is_locked,
                "reason": reason,
                "note": operator_note,
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                if is_locked {
                    "TRADING_LOCKED"
                } else {
                    "TRADING_UNLOCKED"
                },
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

    /// Loads durable trading lock state for `(account_id, mode)`, if recorded.
    pub fn load_trading_lock_state(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<Option<TradingLockStateRow>, StorageError> {
        let row = self
            .conn
            .query_row(
                "SELECT is_locked, reason, locked_utc, updated_utc
                 FROM trading_lock_state
                 WHERE account_id = ?1 AND mode = ?2",
                params![account_id, mode.as_db_str()],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((locked_int, reason, locked_utc_str, updated_utc_str)) => {
                let locked_utc = locked_utc_str
                    .map(|s| {
                        DateTime::parse_from_rfc3339(&s)
                            .map(|dt| dt.with_timezone(&Utc))
                            .map_err(|e| {
                                StorageError::Domain(format!("invalid locked_utc '{s}': {e}"))
                            })
                    })
                    .transpose()?;
                let updated_utc = DateTime::parse_from_rfc3339(&updated_utc_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|e| {
                        StorageError::Domain(format!(
                            "invalid updated_utc '{updated_utc_str}': {e}"
                        ))
                    })?;
                Ok(Some(TradingLockStateRow {
                    is_locked: locked_int != 0,
                    reason,
                    locked_utc,
                    updated_utc,
                }))
            }
        }
    }

    /// Appends an audited operational event (e.g. `TRADING_LOCKED`, `TRADING_UNLOCKED`,
    /// `SESSION_LOGGED_IN`, `SESSION_LOGGED_OUT`, `LEDGER_BACKUP_CREATED`).
    pub fn record_operator_event(
        &mut self,
        event_type: &str,
        payload_json: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                event_type,
                payload_json,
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

fn write_accepted_diffs_tx(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
    mode: TradingMode,
    diffs: &BTreeMap<String, i64>,
    ist_date: &str,
    note: &str,
    now_utc: DateTime<Utc>,
) -> Result<(), StorageError> {
    tx.execute(
        "DELETE FROM accepted_position_diffs WHERE account_id = ?1 AND mode = ?2",
        params![account_id, mode.as_db_str()],
    )?;
    for (instrument, diff) in diffs {
        tx.execute(
            "INSERT INTO accepted_position_diffs
             (account_id, mode, instrument, accepted_diff, ist_date, note, accepted_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                account_id,
                mode.as_db_str(),
                instrument,
                diff,
                ist_date,
                note,
                now_utc.to_rfc3339(),
            ],
        )?;
    }
    Ok(())
}
