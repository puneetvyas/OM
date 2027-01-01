mod fills;
mod instruments;
mod orders;
pub use orders::RecentSubmission;
mod state_blobs;
#[cfg(test)]
mod tests;

use crate::audit::{self, AnchorStoreError, AuditAnchor, AuditAnchorStore, AuditOpError};
use crate::keychain::SecretString;
use crate::migrations;
use chrono::{DateTime, Utc};
use om_domain::{Money, Order, Price, TradingMode};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("domain parse error: {0}")]
    Domain(String),
    #[error("account not found: {0}")]
    AccountNotFound(String),
    #[error("stale order version for {internal_id}: expected version {expected_version}")]
    StaleOrderVersion {
        internal_id: Uuid,
        expected_version: u64,
    },
    #[error("fill does not match order: {0}")]
    FillOrderMismatch(String),
    #[error("sum of fills ({fills_sum}) exceeds order.filled_quantity ({order_filled})")]
    FillQuantityExceedsOrder { fills_sum: u64, order_filled: u64 },
    #[error("conflicting duplicate fill for ({broker_order_id}, {broker_trade_id}): {detail}")]
    ConflictingDuplicateFill {
        broker_order_id: String,
        broker_trade_id: String,
        detail: String,
    },
    #[error("audit integrity check failed: {0}")]
    AuditIntegrity(String),
    #[error("audit anchor persistence failed: {0}")]
    Anchor(String),
}

impl From<AuditOpError> for StorageError {
    fn from(err: AuditOpError) -> Self {
        match err {
            AuditOpError::Sqlite(e) => Self::Sqlite(e),
            AuditOpError::Integrity(e) => Self::AuditIntegrity(e.to_string()),
        }
    }
}

/// Outcome of a committed ledger write.
///
/// Separates a successful SQLite commit from an external anchor I/O error so callers NEVER
/// mistake a committed DB write for a failed transaction or retry a duplicate insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    Committed,
    CommittedAnchorPending { anchor_error: String },
}

/// Whether recorded `fills` rows account for all of `order.filled_quantity` yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillCompleteness {
    /// `SUM(fills.qty) == order.filled_quantity`.
    Complete,
    /// Valid trade saved, but remaining individual trades from `GET /trades` have not all arrived yet.
    /// Reconciliation flags an unresolved shortfall as a mismatch.
    Incomplete { missing: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillWriteOutcome {
    Applied {
        write: WriteOutcome,
        fills: FillCompleteness,
    },
    DuplicateIgnored,
}

/// An order whose `filled_quantity` exceeds the sum of its persisted `fills` rows (used by Phase 1B reconciliation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderFillShortfall {
    pub order: Order,
    pub recorded_fills_qty: u64,
    pub missing_qty: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub account_id: String,
    pub label: String,
    pub color_hex: String,
    pub mode_default: TradingMode,
    pub bod_capital: Money,
    pub is_halted: bool,
    pub halt_reason: Option<String>,
    pub updated_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillRecord {
    pub fill_id: Uuid,
    pub internal_id: Uuid,
    pub broker_order_id: String,
    pub broker_trade_id: String,
    pub qty: u64,
    pub price: Price,
    pub est_charges: Money,
    pub actual_charges: Option<Money>,
    pub filled_utc: DateTime<Utc>,
}

/// Persisted active & pending next-day risk configuration JSON row (`risk_config_state`, Migration 003).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskConfigStateRow {
    pub active_risk_json: String,
    pub pending_effective_ist_date: Option<String>,
    pub pending_risk_json: Option<String>,
}

/// Persisted trading lock state (`trading_lock_state`, Migration 005, `SEC-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradingLockStateRow {
    pub is_locked: bool,
    pub reason: Option<String>,
    pub locked_utc: Option<DateTime<Utc>>,
    pub updated_utc: DateTime<Utc>,
}

/// Persisted `risk_decisions` table row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskDecisionRecord {
    pub decision_id: Uuid,
    pub internal_id: Uuid,
    pub result: String,
    pub rules_json: String,
    pub snapshot_json: String,
    pub override_note: Option<String>,
    pub decided_utc: DateTime<Utc>,
}

/// Transactional SQLite Ledger & Keyed Tamper-Evident Audit Store (INT-1..2, INT-5, STP-5, SEC-7).
///
/// ## Audit Failure-Handling Contract
///
/// | Failure | Latch `integrity_failed` | Allow SQLite commit | Replace external anchor |
/// | --- | --- | --- | --- |
/// | Valid anchor and chain | No | Yes | Yes |
/// | Malformed JSON anchor | Yes | No | No |
/// | Invalid binary / non-UTF-8 anchor | Yes | No | No |
/// | Invalid anchor HMAC signature | Yes | No | No |
/// | Audit row data corruption (`BLOB` in `TEXT`, etc.) | Yes | No | No |
/// | Unexpected audit head / deleted tail | Yes | No | No |
/// | Anchor missing mid-session | Yes | No | No |
/// | Audit log empty while other tables have data | Yes | No | No |
/// | Audit table missing or altered | Yes | No | No |
/// | Temporary anchor read I/O failure | No | Yes (`CommittedAnchorPending`) | **No** (deferred until verified) |
/// | Temporary anchor write I/O failure | No | Yes (`CommittedAnchorPending`) | Retry via `sync_anchor()` |
/// | Temporary SQLite failure (busy / disk full) | No | Transaction fails (`Sqlite`) | No |
pub struct Ledger {
    conn: Connection,
    audit_hmac_key: SecretString,
    audit_anchor: Option<Box<dyn AuditAnchorStore>>,
    /// Tracks whether an anchor has ever been persisted (prevents deleted anchor auto-recovery).
    anchor_ever_persisted: bool,
    /// Expected `(seq, entry_hash)` of the `audit_log` head verified inside every write tx.
    expected_head: Option<(i64, String)>,
    /// Set to `true` (fail-closed) if active-session audit divergence is detected.
    /// While `true`, all writes/syncs fail closed and `is_account_halted` reports `true`.
    integrity_failed: bool,
}

impl Ledger {
    pub(crate) fn backup_snapshot_inputs(
        &self,
    ) -> Result<(&Connection, &SecretString, Option<AuditAnchor>), StorageError> {
        let anchor = match &self.audit_anchor {
            Some(store) => store
                .load_anchor()
                .map_err(|e| StorageError::Anchor(e.to_string()))?,
            None => None,
        };
        Ok((&self.conn, &self.audit_hmac_key, anchor))
    }

    /// Production constructor: requires BOTH an HMAC key (from OS Keychain) and an external anchor store,
    /// and **verifies the existing audit chain + signed anchor BEFORE allowing any write**.
    ///
    /// - Rejects truncated logs, tampered rows, wrong HMAC keys, edited anchors, missing anchors,
    ///   or a wiped `audit_log` on a DB containing ledger rows.
    /// - Allows an anchor legitimately behind the DB (crash between SQLite commit and anchor write)
    ///   provided the anchor's HMAC signature and matching row hash both verify cleanly.
    pub fn open(
        path: impl AsRef<Path>,
        audit_hmac_key: SecretString,
        audit_anchor: Box<dyn AuditAnchorStore>,
    ) -> Result<Self, StorageError> {
        let path_ref = path.as_ref();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if !path_ref.exists() {
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(path_ref);
            }
            let _ = std::fs::set_permissions(path_ref, std::fs::Permissions::from_mode(0o600));
        }
        let mut conn = Connection::open(path_ref)?;
        migrations::run_migrations(&mut conn)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path_ref, std::fs::Permissions::from_mode(0o600));
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path_ref.as_os_str().to_os_string();
                sidecar.push(suffix);
                let sidecar_path = std::path::PathBuf::from(sidecar);
                if sidecar_path.exists() {
                    let _ = std::fs::set_permissions(
                        &sidecar_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
            }
        }
        let (verification, anchor_present) = validate_audit_integrity(AuditValidationRequest {
            conn: &conn,
            hmac_key: audit_hmac_key.expose_secret().as_bytes(),
            anchor_store: Some(audit_anchor.as_ref()),
            anchor_required: true,
            expected_head: None,
        })?;

        let anchor_ever_persisted = anchor_present || verification.entries_checked > 0;
        let expected_head = (verification.latest_seq > 0)
            .then_some((verification.latest_seq, verification.latest_hash));
        Ok(Self {
            conn,
            audit_hmac_key,
            audit_anchor: Some(audit_anchor),
            anchor_ever_persisted,
            expected_head,
            integrity_failed: false,
        })
    }

    /// Explicit operator-only recovery step when an anchor file was legitimately lost or damaged
    /// (e.g., backup restore or zero-byte file after power loss).
    ///
    /// - Refuses if a parseable anchor already exists (never masks an ahead or forged anchor).
    /// - Verifies the full HMAC-keyed chain and non-wiped ledger invariant BEFORE moving any file.
    /// - If the existing anchor is malformed/damaged, renames it aside as preserved forensic evidence
    ///   and records the quarantine path & parse error inside the `AUDIT_ANCHOR_RECOVERED` audit entry.
    /// - Writes and fsyncs a fresh signed anchor at the new audit head.
    pub fn operator_recover_missing_anchor(
        path: impl AsRef<Path>,
        audit_hmac_key: SecretString,
        audit_anchor: Box<dyn AuditAnchorStore>,
        operator_note: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, StorageError> {
        if operator_note.trim().is_empty() {
            return Err(StorageError::Domain(
                "operator_note must not be empty for missing-anchor recovery".into(),
            ));
        }
        let mut conn = Connection::open(path)?;
        migrations::run_migrations(&mut conn)?;
        let malformed_err = match audit_anchor.load_anchor() {
            Ok(Some(_)) => {
                return Err(StorageError::AuditIntegrity(
                    "cannot run anchor recovery: a parseable anchor already exists".into(),
                ));
            }
            Err(AnchorStoreError::Malformed(msg)) => Some(msg),
            Err(AnchorStoreError::Io(msg)) => return Err(StorageError::Anchor(msg)),
            Ok(None) => None,
        };

        let key_bytes = audit_hmac_key.expose_secret().as_bytes().to_vec();
        let (verification, _) = validate_audit_integrity(AuditValidationRequest {
            conn: &conn,
            hmac_key: &key_bytes,
            anchor_store: None,
            anchor_required: false,
            expected_head: None,
        })?;

        let quarantined_anchor_path = if malformed_err.is_some() {
            let suffix = now_utc.format("%Y%m%dT%H%M%S%.3fZ").to_string();
            audit_anchor
                .quarantine_malformed_anchor(&suffix)
                .map_err(map_anchor_store_error)?
        } else {
            None
        };

        let prev_head = (verification.latest_seq > 0)
            .then_some((verification.latest_seq, verification.latest_hash.clone()));
        let recovery_kind = if malformed_err.is_some() {
            "malformed_anchor"
        } else {
            "missing_anchor"
        };
        let payload = serde_json::json!({
            "recovery_kind": recovery_kind,
            "previous_latest_seq": verification.latest_seq,
            "previous_latest_hash": verification.latest_hash,
            "malformed_parse_error": malformed_err,
            "quarantined_anchor_path": quarantined_anchor_path,
            "operator_note": operator_note,
            "recovered_utc": now_utc.to_rfc3339(),
        })
        .to_string();
        let tx = conn.transaction()?;
        let entry = audit::append_entry_checked(
            &tx,
            &key_bytes,
            prev_head.as_ref().map(|(s, h)| (*s, h.as_str())),
            "AUDIT_ANCHOR_RECOVERED",
            &payload,
            now_utc,
        )?;
        tx.commit()?;

        let signed = AuditAnchor::sign(
            &key_bytes,
            entry.seq,
            entry.entry_hash.clone(),
            entry.created_utc,
        );
        audit_anchor
            .save_anchor(&signed)
            .map_err(map_anchor_store_error)?;

        Ok(Self {
            conn,
            audit_hmac_key,
            audit_anchor: Some(audit_anchor),
            anchor_ever_persisted: true,
            expected_head: Some((entry.seq, entry.entry_hash)),
            integrity_failed: false,
        })
    }

    /// In-memory constructor for tests and ephemeral paper simulations (still HMAC-keyed).
    pub fn open_in_memory(
        audit_hmac_key: SecretString,
        audit_anchor: Option<Box<dyn AuditAnchorStore>>,
    ) -> Result<Self, StorageError> {
        let mut conn = Connection::open_in_memory()?;
        migrations::run_migrations(&mut conn)?;
        Ok(Self {
            conn,
            audit_hmac_key,
            audit_anchor,
            anchor_ever_persisted: false,
            expected_head: None,
            integrity_failed: false,
        })
    }

    /// Lets tests corrupt or inspect rows. Production code uses the methods of `Ledger`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// True if active-session audit divergence has been detected; trading must remain halted.
    pub fn is_integrity_failed(&self) -> bool {
        self.integrity_failed
    }

    fn ensure_integrity_ok(&self) -> Result<(), StorageError> {
        if self.integrity_failed {
            return Err(StorageError::AuditIntegrity(
                "ledger is in integrity-failed halted state; restart or investigate audit divergence"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Pre-write fail-closed guard enforcing the failure-handling contract:
    /// - Refuses & latches `integrity_failed` on malformed/non-UTF-8 anchor, invalid signature,
    ///   or mid-session anchor deletion (preserving evidence untouched).
    /// - On transient `AnchorStoreError::Io` during anchor read, does NOT latch and allows the
    ///   SQLite commit for fill durability, but returns `AnchorWritePolicy::DeferReplace` so an
    ///   unverified external anchor is NEVER overwritten (`CommittedAnchorPending`).
    fn ensure_writable_integrity(&mut self) -> Result<AnchorWritePolicy, StorageError> {
        self.ensure_integrity_ok()?;
        let anchor_check = match &self.audit_anchor {
            Some(store) => match store.load_anchor() {
                Ok(Some(a)) => {
                    if !a.verify_signature(self.key_bytes()) {
                        Err(StorageError::AuditIntegrity(
                            audit::AuditError::AnchorSignatureInvalid.to_string(),
                        ))
                    } else {
                        Ok(AnchorWritePolicy::AllowReplace)
                    }
                }
                Ok(None) if self.anchor_ever_persisted => Err(StorageError::AuditIntegrity(
                    "external audit anchor missing mid-session".into(),
                )),
                Ok(None) => Ok(AnchorWritePolicy::AllowReplace),
                Err(AnchorStoreError::Malformed(msg)) => Err(StorageError::AuditIntegrity(
                    format!("external audit anchor malformed/corrupted: {msg}"),
                )),
                // Never overwrite an anchor whose existing contents could not be verified!
                Err(AnchorStoreError::Io(msg)) => {
                    Ok(AnchorWritePolicy::DeferReplace { read_error: msg })
                }
            },
            None => Ok(AnchorWritePolicy::AllowReplace),
        };
        self.mark_integrity_failed_if_audit_err(anchor_check)
    }

    fn mark_integrity_failed_if_audit_err<T>(
        &mut self,
        res: Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        if matches!(res, Err(StorageError::AuditIntegrity(_))) {
            self.integrity_failed = true;
        }
        res
    }

    fn key_bytes(&self) -> &[u8] {
        self.audit_hmac_key.expose_secret().as_bytes()
    }

    fn persist_anchor_nonfatal(
        &mut self,
        entry: &audit::AuditEntry,
        policy: AnchorWritePolicy,
    ) -> WriteOutcome {
        if let AnchorWritePolicy::DeferReplace { read_error } = policy {
            return WriteOutcome::CommittedAnchorPending {
                anchor_error: format!(
                    "deferred anchor replacement until existing anchor can be verified: {read_error}"
                ),
            };
        }
        let Some(store) = &self.audit_anchor else {
            return WriteOutcome::Committed;
        };
        let signed = AuditAnchor::sign(
            self.key_bytes(),
            entry.seq,
            entry.entry_hash.clone(),
            entry.created_utc.clone(),
        );
        match store.save_anchor(&signed) {
            Ok(()) => {
                self.anchor_ever_persisted = true;
                WriteOutcome::Committed
            }
            Err(anchor_error) => WriteOutcome::CommittedAnchorPending {
                anchor_error: anchor_error.to_string(),
            },
        }
    }

    /// Advances the signed external anchor to the committed `audit_log` head **only after**
    /// centralized audit validation (chain, external anchor, non-wiped invariant, and active-session
    /// `expected_head`) succeeds. Latches `integrity_failed` on any integrity or malformed-anchor error.
    pub fn sync_anchor(&mut self) -> Result<(), StorageError> {
        self.ensure_integrity_ok()?;
        let res = validate_audit_integrity(AuditValidationRequest {
            conn: &self.conn,
            hmac_key: self.key_bytes(),
            anchor_store: self.audit_anchor.as_deref(),
            anchor_required: self.audit_anchor.is_some() && self.anchor_ever_persisted,
            expected_head: Some(self.expected_head.clone()),
        });
        let (verification, _) = self.mark_integrity_failed_if_audit_err(res)?;

        if verification.entries_checked > 0 {
            let latest_res = audit::latest_entry(&self.conn).map_err(StorageError::from);
            let latest = self.mark_integrity_failed_if_audit_err(latest_res)?;
            if let (Some(store), Some(head)) = (&self.audit_anchor, latest) {
                let signed = AuditAnchor::sign(
                    self.key_bytes(),
                    head.seq,
                    head.entry_hash,
                    head.created_utc,
                );
                store.save_anchor(&signed).map_err(map_anchor_store_error)?;
                self.anchor_ever_persisted = true;
            }
        }
        Ok(())
    }

    /// True if no orders or audit rows exist yet — signals empty-DB cold boot -> HALTED (ADR-13).
    pub fn is_empty_cold_db(&self) -> Result<bool, StorageError> {
        let order_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))?;
        let audit_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))?;
        Ok(order_count == 0 && audit_count == 0)
    }

    /// O(1) steady-state audit head check for periodic reconciliation loops.
    ///
    /// Verifies that `integrity_failed` is false and the latest `audit_log` row matches the
    /// active session's `expected_head` without scanning the entire history on every tick.
    /// Startup and `tt doctor` still perform full O(N) `verify_audit_chain()`.
    pub fn verify_audit_head_fast(&mut self) -> Result<(), StorageError> {
        self.ensure_integrity_ok()?;
        let latest_res = audit::latest_entry(&self.conn).map_err(StorageError::from);
        let latest = self.mark_integrity_failed_if_audit_err(latest_res)?;
        let observed = latest.map(|e| (e.seq, e.entry_hash));
        if observed != self.expected_head {
            self.integrity_failed = true;
            return Err(StorageError::AuditIntegrity(format!(
                "audit head diverged during active session: expected {:?}, observed {:?}",
                self.expected_head, observed
            )));
        }
        Ok(())
    }

    /// Lists all account IDs present in the ledger (used by disaster-recovery restore).
    pub fn list_account_ids(&self) -> Result<Vec<String>, StorageError> {
        let mut stmt = self
            .conn
            .prepare("SELECT account_id FROM accounts ORDER BY account_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Loads an account record by `account_id` (Phase 1D core daemon / risk snapshot).
    pub fn get_account(&self, account_id: &str) -> Result<Option<AccountRecord>, StorageError> {
        use rusqlite::OptionalExtension;
        type RawAccountRow = (
            String,
            String,
            String,
            String,
            String,
            i32,
            Option<String>,
            String,
        );
        let row: Option<RawAccountRow> = self
            .conn
            .query_row(
                "SELECT account_id, label, color_hex, mode_default, bod_capital_dec, is_halted, halt_reason, updated_utc
                 FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            account_id,
            label,
            color_hex,
            mode_str,
            bod_str,
            is_halted,
            halt_reason,
            updated_str,
        )) = row
        else {
            return Ok(None);
        };
        let mode_default = match mode_str.trim().to_ascii_uppercase().as_str() {
            "PAPER" => TradingMode::Paper,
            "LIVE" => TradingMode::Live,
            other => {
                return Err(StorageError::Domain(format!(
                    "invalid mode_default '{other}'"
                )));
            }
        };
        let bod_capital = Money::from_str_exact(&bod_str)
            .map_err(|e| StorageError::Domain(format!("invalid bod_capital '{bod_str}': {e}")))?;
        let updated_utc = DateTime::parse_from_rfc3339(&updated_str)
            .map_err(|e| StorageError::Domain(format!("invalid updated_utc '{updated_str}': {e}")))?
            .with_timezone(&Utc);
        Ok(Some(AccountRecord {
            account_id,
            label,
            color_hex,
            mode_default,
            bod_capital,
            is_halted: is_halted != 0 || self.integrity_failed,
            halt_reason,
            updated_utc,
        }))
    }

    /// Inserts a new account or refreshes metadata/capital on conflict.
    ///
    /// **STP-5:** Never overwrites `is_halted` or `halt_reason` on an existing account.
    pub fn upsert_account(&mut self, acc: &AccountRecord) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let entry_res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            tx.execute(
                "INSERT INTO accounts (account_id, label, color_hex, mode_default, bod_capital_dec, is_halted, halt_reason, updated_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(account_id) DO UPDATE SET
                   label = excluded.label,
                   color_hex = excluded.color_hex,
                   mode_default = excluded.mode_default,
                   bod_capital_dec = excluded.bod_capital_dec,
                   updated_utc = excluded.updated_utc",
                params![
                    acc.account_id,
                    acc.label,
                    acc.color_hex,
                    acc.mode_default.as_db_str(),
                    acc.bod_capital.to_string(),
                    i32::from(acc.is_halted),
                    acc.halt_reason,
                    acc.updated_utc.to_rfc3339(),
                ],
            )?;
            let payload = serde_json::json!({
                "account_id": acc.account_id,
                "label": acc.label,
                "mode_default": acc.mode_default.as_db_str(),
                "bod_capital": acc.bod_capital.to_string(),
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "ACCOUNT_UPSERT",
                &payload,
                acc.updated_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(entry_res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Persists Halt / Resume state across restarts (STP-5).
    pub fn set_account_halted(
        &mut self,
        account_id: &str,
        halted: bool,
        reason: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let entry_res = (|| -> Result<audit::AuditEntry, StorageError> {
            let tx = self.conn.transaction()?;
            let changed = tx.execute(
                "UPDATE accounts SET is_halted = ?1, halt_reason = ?2, updated_utc = ?3 WHERE account_id = ?4",
                params![i32::from(halted), reason, now_utc.to_rfc3339(), account_id],
            )?;
            if changed == 0 {
                return Err(StorageError::AccountNotFound(account_id.to_string()));
            }
            let payload = serde_json::json!({
                "account_id": account_id,
                "is_halted": halted,
                "reason": reason,
            })
            .to_string();
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                if halted { "RISK_HALT" } else { "RISK_RESUME" },
                &payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok(entry)
        })();
        let entry = self.mark_integrity_failed_if_audit_err(entry_res)?;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Returns `true` if the account is halted OR if active-session audit integrity has failed (fail-closed).
    pub fn is_account_halted(&self, account_id: &str) -> Result<bool, StorageError> {
        if self.integrity_failed {
            return Ok(true);
        }
        let flag: Option<i32> = self
            .conn
            .query_row(
                "SELECT is_halted FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?;
        match flag {
            Some(v) => Ok(v != 0),
            None => Err(StorageError::AccountNotFound(account_id.to_string())),
        }
    }

    /// Verifies the full HMAC-SHA256 audit chain, signed external anchor, non-wiped invariant,
    /// and active-session `expected_head` via the centralized audit validator.
    /// Latches `integrity_failed = true` (halting trading) on any `AuditIntegrity` error.
    pub fn verify_audit_chain(&mut self) -> Result<audit::AuditVerification, StorageError> {
        self.ensure_integrity_ok()?;
        let res = validate_audit_integrity(AuditValidationRequest {
            conn: &self.conn,
            hmac_key: self.key_bytes(),
            anchor_store: self.audit_anchor.as_deref(),
            anchor_required: self.audit_anchor.is_some(),
            expected_head: Some(self.expected_head.clone()),
        });
        let (verification, _) = self.mark_integrity_failed_if_audit_err(res)?;
        Ok(verification)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnchorWritePolicy {
    /// Existing anchor verified cleanly (or no anchor store configured): safe to update anchor.
    AllowReplace,
    /// Existing anchor could not be read due to transient I/O: keep SQLite commit, defer anchor overwrite.
    DeferReplace { read_error: String },
}

struct AuditValidationRequest<'a> {
    conn: &'a Connection,
    hmac_key: &'a [u8],
    anchor_store: Option<&'a dyn AuditAnchorStore>,
    anchor_required: bool,
    expected_head: Option<Option<(i64, String)>>,
}

fn map_anchor_store_error(err: AnchorStoreError) -> StorageError {
    match err {
        AnchorStoreError::Malformed(msg) => StorageError::AuditIntegrity(format!(
            "external audit anchor malformed/corrupted: {msg}"
        )),
        AnchorStoreError::Io(msg) => StorageError::Anchor(msg),
    }
}

/// Centralized audit integrity validator shared by `open`, `operator_recover_missing_anchor`,
/// `verify_audit_chain`, and `sync_anchor`.
fn validate_audit_integrity(
    req: AuditValidationRequest<'_>,
) -> Result<(audit::AuditVerification, bool), StorageError> {
    let anchor = match req.anchor_store {
        Some(store) => store.load_anchor().map_err(map_anchor_store_error)?,
        None => None,
    };
    let anchor_present = anchor.is_some();

    let verification =
        audit::verify_chain(req.conn, req.hmac_key, req.anchor_required, anchor.as_ref())?;

    if verification.entries_checked == 0 && has_any_ledger_rows(req.conn)? {
        return Err(StorageError::AuditIntegrity(
            "audit_log is empty while ledger tables contain data (possible full audit wipe)".into(),
        ));
    }

    if let Some(expected) = req.expected_head {
        let current_head = (verification.latest_seq > 0)
            .then_some((verification.latest_seq, verification.latest_hash.clone()));
        if current_head != expected {
            return Err(StorageError::AuditIntegrity(format!(
                "active-session audit head diverged: expected {expected:?}, found {current_head:?}"
            )));
        }
    }

    Ok((verification, anchor_present))
}

fn has_any_ledger_rows(conn: &Connection) -> rusqlite::Result<bool> {
    let has_rows: i32 = conn.query_row(
        "SELECT (
            EXISTS(SELECT 1 FROM accounts) OR
            EXISTS(SELECT 1 FROM orders) OR
            EXISTS(SELECT 1 FROM order_events) OR
            EXISTS(SELECT 1 FROM fills) OR
            EXISTS(SELECT 1 FROM risk_decisions) OR
            EXISTS(SELECT 1 FROM risk_config_state) OR
            EXISTS(SELECT 1 FROM flatten_sessions) OR
            EXISTS(SELECT 1 FROM accepted_position_diffs) OR
            EXISTS(SELECT 1 FROM trading_lock_state)
        )",
        [],
        |r| r.get(0),
    )?;
    Ok(has_rows != 0)
}
