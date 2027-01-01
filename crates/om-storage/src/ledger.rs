use crate::audit::{self, AnchorStoreError, AuditAnchor, AuditAnchorStore, AuditOpError};
use crate::keychain::SecretString;
use crate::migrations;
use chrono::{DateTime, Utc};
use om_domain::{
    ClientTag, Exchange, InFlightOps, MarketProtection, Money, Order, OrderRole, OrderSource,
    OrderState, OrderType, Price, Product, Side, TradingMode, Validity,
};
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
/// ## Audit Failure-Handling Contract (Round 8 Matrix)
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
    /// Expected `(seq, entry_hash)` of the `audit_log` head verified inside every write tx (R4-3).
    expected_head: Option<(i64, String)>,
    /// Set to `true` (fail-closed) if active-session audit divergence is detected (R4-3).
    /// While `true`, all writes/syncs fail closed and `is_account_halted` reports `true`.
    integrity_failed: bool,
}

impl Ledger {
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
        let mut conn = Connection::open(path)?;
        migrations::run_migrations(&mut conn)?;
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
    /// (e.g., backup restore or zero-byte file after power loss — R7-4).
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

    /// Pre-write fail-closed guard enforcing the Round 8 failure-handling matrix:
    /// - Refuses & latches `integrity_failed` on malformed/non-UTF-8 anchor, invalid signature,
    ///   or mid-session anchor deletion (preserving evidence untouched).
    /// - On transient `AnchorStoreError::Io` during anchor read, does NOT latch and allows the
    ///   SQLite commit for fill durability, but returns `AnchorWritePolicy::DeferReplace` so an
    ///   unverified external anchor is NEVER overwritten (`CommittedAnchorPending`, R8-3).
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
                // R8-3: Never overwrite an anchor whose existing contents could not be verified!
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
    /// `expected_head`) succeeds. Latches `integrity_failed` on any integrity or malformed-anchor error (R6-3).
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

    /// Inserts a new account or refreshes metadata/capital on conflict.
    ///
    /// **STP-5 (Blocker #9):** Never overwrites `is_halted` or `halt_reason` on an existing account.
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

    /// Persists Halt / Resume state across restarts (STP-5, Blocker #8).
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

    /// Atomically persists a new Draft (`from_state == None`) or updates an existing order with
    /// optimistic concurrency (`version` check).
    pub fn save_order_transition(
        &mut self,
        order: &mut Order,
        from_state: Option<OrderState>,
        event_label: &str,
        detail_json: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<(u64, audit::AuditEntry), StorageError> {
            let tx = self.conn.transaction()?;
            let new_version =
                persist_order_in_tx(&tx, order, from_state, event_label, detail_json, now_utc)?;
            let audit_payload =
                build_order_audit_payload(order, from_state, event_label, new_version);
            let entry = audit::append_entry_checked(
                &tx,
                key.expose_secret().as_bytes(),
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "ORDER_TRANSITION",
                &audit_payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok((new_version, entry))
        })();
        let (new_version, entry) = self.mark_integrity_failed_if_audit_err(res)?;
        order.version = new_version;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Atomically cross-checks `fill` vs. `order` (`internal_id`, `broker_order_id`, `qty > 0`),
    /// inserts the deduplicated fill (verifying exact numeric match on conflict — R4-1), checks `SUM(fills.qty)`
    /// against `order.filled_quantity`, updates `orders` with optimistic `version`, and seals `audit_log`
    /// with active-session head continuity (R4-3) inside ONE SQLite transaction.
    pub fn record_fill_and_order_transition(
        &mut self,
        order: &mut Order,
        from_state: OrderState,
        event_label: &str,
        detail_json: &str,
        fill: &FillRecord,
        now_utc: DateTime<Utc>,
    ) -> Result<FillWriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        if fill.internal_id != order.internal_id {
            return Err(StorageError::FillOrderMismatch(format!(
                "fill.internal_id ({}) != order.internal_id ({})",
                fill.internal_id, order.internal_id
            )));
        }
        if order.broker_order_id.as_deref() != Some(fill.broker_order_id.as_str()) {
            return Err(StorageError::FillOrderMismatch(format!(
                "fill.broker_order_id ({}) != order.broker_order_id ({:?})",
                fill.broker_order_id, order.broker_order_id
            )));
        }
        if fill.qty == 0 {
            return Err(StorageError::FillOrderMismatch(
                "fill.qty must be > 0".into(),
            ));
        }

        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        enum TxOutcome {
            Duplicate,
            Applied {
                new_version: u64,
                completeness: FillCompleteness,
                entry: audit::AuditEntry,
            },
        }
        let res = (|| -> Result<TxOutcome, StorageError> {
            let key_bytes = key.expose_secret().as_bytes();
            let tx = self.conn.transaction()?;

            let changed = tx.execute(
                "INSERT OR IGNORE INTO fills (
                    fill_id, internal_id, broker_order_id, broker_trade_id,
                    qty, price_dec, est_charges_dec, actual_charges_dec, filled_utc
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    fill.fill_id.to_string(),
                    fill.internal_id.to_string(),
                    fill.broker_order_id,
                    fill.broker_trade_id,
                    fill.qty as i64,
                    fill.price.to_string(),
                    fill.est_charges.to_string(),
                    fill.actual_charges.map(|m| m.to_string()),
                    fill.filled_utc.to_rfc3339(),
                ],
            )?;
            if changed == 0 {
                // R4-1: Compare incoming fill against persisted record numerically (Price == Decimal);
                // ignore ONLY exact duplicates (e.g., 1499.50 == 1499.5).
                let (persisted_internal_id, persisted_qty, persisted_price_str): (
                    String,
                    i64,
                    String,
                ) = tx.query_row(
                    "SELECT internal_id, qty, price_dec FROM fills
                     WHERE broker_order_id = ?1 AND broker_trade_id = ?2",
                    params![fill.broker_order_id, fill.broker_trade_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                let persisted_price =
                    Price::from_str_exact(&persisted_price_str).map_err(StorageError::Domain)?;
                let incoming_internal_id = fill.internal_id.to_string();
                tx.rollback()?;
                if persisted_internal_id == incoming_internal_id
                    && persisted_qty == fill.qty as i64
                    && persisted_price == fill.price
                {
                    return Ok(TxOutcome::Duplicate);
                }
                return Err(StorageError::ConflictingDuplicateFill {
                    broker_order_id: fill.broker_order_id.clone(),
                    broker_trade_id: fill.broker_trade_id.clone(),
                    detail: format!(
                        "persisted(order={persisted_internal_id}, qty={persisted_qty}, price={persisted_price}) != incoming(order={incoming_internal_id}, qty={}, price={})",
                        fill.qty, fill.price
                    ),
                });
            }

            let fills_sum = tx.query_row(
                "SELECT COALESCE(SUM(qty), 0) FROM fills WHERE internal_id = ?1",
                [order.internal_id.to_string()],
                |r| r.get::<_, i64>(0),
            )? as u64;

            if fills_sum > order.filled_quantity {
                tx.rollback()?;
                return Err(StorageError::FillQuantityExceedsOrder {
                    fills_sum,
                    order_filled: order.filled_quantity,
                });
            }
            let completeness = if fills_sum == order.filled_quantity {
                FillCompleteness::Complete
            } else {
                FillCompleteness::Incomplete {
                    missing: order.filled_quantity - fills_sum,
                }
            };

            let new_version = persist_order_in_tx(
                &tx,
                order,
                Some(from_state),
                event_label,
                detail_json,
                now_utc,
            )?;
            let fill_payload = serde_json::to_string(fill)?;
            let fill_entry = audit::append_entry_checked(
                &tx,
                key_bytes,
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "FILL_RECORDED",
                &fill_payload,
                fill.filled_utc,
            )?;
            let audit_payload =
                build_order_audit_payload(order, Some(from_state), event_label, new_version);
            let entry = audit::append_entry_checked(
                &tx,
                key_bytes,
                Some((fill_entry.seq, fill_entry.entry_hash.as_str())),
                "ORDER_TRANSITION",
                &audit_payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok(TxOutcome::Applied {
                new_version,
                completeness,
                entry,
            })
        })();

        match self.mark_integrity_failed_if_audit_err(res)? {
            TxOutcome::Duplicate => Ok(FillWriteOutcome::DuplicateIgnored),
            TxOutcome::Applied {
                new_version,
                completeness,
                entry,
            } => {
                order.version = new_version;
                self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
                let write = self.persist_anchor_nonfatal(&entry, anchor_policy);
                Ok(FillWriteOutcome::Applied {
                    write,
                    fills: completeness,
                })
            }
        }
    }

    /// Returns every order whose `filled_quantity` exceeds the sum of its persisted `fills` rows,
    /// ordered oldest first, so Phase 1B reconciliation can fetch missing trades from `GET /trades`.
    pub fn find_orders_with_fill_shortfall(&self) -> Result<Vec<OrderFillShortfall>, StorageError> {
        let sql = format!(
            "{SELECT_ORDER_COLS}, COALESCE((SELECT SUM(f.qty) FROM fills f WHERE f.internal_id = orders.internal_id), 0) AS recorded_qty
             FROM orders
             WHERE filled_quantity > COALESCE((SELECT SUM(f.qty) FROM fills f WHERE f.internal_id = orders.internal_id), 0)
             ORDER BY created_utc ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            let order_res = row_to_order(r)?;
            let recorded_qty: i64 = r.get(32)?;
            Ok((order_res, recorded_qty as u64))
        })?;
        let mut shortfalls = Vec::new();
        for row in rows {
            let (order_res, recorded_fills_qty) = row?;
            let order = order_res?;
            let missing_qty = order.filled_quantity.saturating_sub(recorded_fills_qty);
            shortfalls.push(OrderFillShortfall {
                order,
                recorded_fills_qty,
                missing_qty,
            });
        }
        Ok(shortfalls)
    }

    /// Exact lookup by `internal_id` (used to resume warning drafts and verify live orders, `P1-A`).
    pub fn find_by_internal_id(&self, internal_id: Uuid) -> Result<Option<Order>, StorageError> {
        self.conn
            .query_row(
                &format!("{SELECT_ORDER_COLS} FROM orders WHERE internal_id = ?1"),
                [internal_id.to_string()],
                row_to_order,
            )
            .optional()?
            .transpose()
    }

    /// Every non-terminal order of one account and mode, oldest first (startup recovery, Flatten sealing).
    pub fn load_open_orders(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<Vec<Order>, StorageError> {
        let mut stmt = self.conn.prepare(&format!(
            "{SELECT_ORDER_COLS} FROM orders
             WHERE account_id = ?1 AND mode = ?2
               AND state IN ('Draft', 'RiskCheck', 'Submitting', 'Unknown', 'UnknownEscalated',
                             'Acknowledged', 'PartiallyFilled')
             ORDER BY created_utc ASC, rowid ASC"
        ))?;
        let rows = stmt.query_map(params![account_id, mode.as_db_str()], row_to_order)?;
        rows.map(|row| row?).collect()
    }

    /// Snapshot JSON of the decision that first admitted an order. Later decisions for the same
    /// order never replace it, so its original constraints survive any number of restarts.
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

    /// Strict idempotency lookup by `(account_id, request_id)` (CLI-6, ACT-2).
    pub fn find_by_request_id(
        &self,
        account_id: &str,
        request_id: &str,
    ) -> Result<Option<Order>, StorageError> {
        self.conn
            .query_row(
                &format!(
                    "{SELECT_ORDER_COLS} FROM orders WHERE account_id = ?1 AND request_id = ?2"
                ),
                params![account_id, request_id],
                row_to_order,
            )
            .optional()?
            .transpose()
    }

    /// Exact Tier-1 lookup by 20-char `client_tag` (ADR-10).
    pub fn find_by_client_tag(&self, tag: &str) -> Result<Option<Order>, StorageError> {
        self.conn
            .query_row(
                &format!("{SELECT_ORDER_COLS} FROM orders WHERE client_tag = ?1"),
                [tag],
                row_to_order,
            )
            .optional()?
            .transpose()
    }

    /// Crash-boot safety step 1 (ADR-09): promotes every persisted `Submitting` row to `Unknown`.
    pub fn promote_submitting_to_unknown_on_boot(
        &mut self,
        now_utc: DateTime<Utc>,
    ) -> Result<(usize, WriteOutcome), StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let initial_head = self.expected_head.clone();
        let res = (|| -> Result<(usize, Option<audit::AuditEntry>), StorageError> {
            let key_bytes = key.expose_secret().as_bytes();
            let tx = self.conn.transaction()?;
            let mut ids: Vec<String> = Vec::new();
            {
                let mut stmt =
                    tx.prepare("SELECT internal_id FROM orders WHERE state = 'Submitting'")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for r in rows {
                    ids.push(r?);
                }
            }
            let mut running_head = initial_head;
            let mut last_entry: Option<audit::AuditEntry> = None;
            for id in &ids {
                tx.execute(
                    "UPDATE orders SET state = 'Unknown', version = version + 1, updated_utc = ?1 WHERE internal_id = ?2",
                    params![now_utc.to_rfc3339(), id],
                )?;
                tx.execute(
                    "INSERT INTO order_events (internal_id, from_state, to_state, event_label, detail_json, created_utc)
                     VALUES (?1, 'Submitting', 'Unknown', 'CrashBootPromote', '{}', ?2)",
                    params![id, now_utc.to_rfc3339()],
                )?;
                let payload =
                    serde_json::json!({"internal_id": id, "reason": "crash_boot_promote"})
                        .to_string();
                let entry = audit::append_entry_checked(
                    &tx,
                    key_bytes,
                    running_head.as_ref().map(|(s, h)| (*s, h.as_str())),
                    "BOOT_PROMOTE_UNKNOWN",
                    &payload,
                    now_utc,
                )?;
                running_head = Some((entry.seq, entry.entry_hash.clone()));
                last_entry = Some(entry);
            }
            tx.commit()?;
            Ok((ids.len(), last_entry))
        })();
        let (count, last_entry) = self.mark_integrity_failed_if_audit_err(res)?;
        let outcome = match last_entry {
            Some(entry) => {
                self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
                self.persist_anchor_nonfatal(&entry, anchor_policy)
            }
            None => WriteOutcome::Committed,
        };
        Ok((count, outcome))
    }

    /// Atomically persists an order admission in **ONE SQLite transaction + ONE anchor sync** (`NFR-2`):
    /// inserts/updates the `orders` row, inserts every lifecycle event in `event_trail` strictly in
    /// **chronological order** (`P1-B`), records the `RiskDecisionRecord` in `risk_decisions`, and
    /// seals both HMAC-chained `audit_log` entries together.
    pub fn persist_order_admission(
        &mut self,
        order: &mut Order,
        from_state: Option<OrderState>,
        event_trail: &[(Option<OrderState>, OrderState, &str, &str)],
        decision: &RiskDecisionRecord,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let expected = self.expected_head.clone();
        let res = (|| -> Result<(u64, audit::AuditEntry), StorageError> {
            let key_bytes = key.expose_secret().as_bytes();
            let tx = self.conn.transaction()?;
            let final_label = event_trail
                .last()
                .map(|(_, _, lbl, _)| *lbl)
                .unwrap_or("OrderAdmission");
            let new_version = upsert_order_row_in_tx(&tx, order, from_state)?;
            // P1-B: Insert every event in strict chronological order (None->Draft, Draft->RiskCheck, ...).
            for (ev_from, ev_to, ev_label, ev_detail) in event_trail {
                tx.execute(
                    "INSERT INTO order_events (internal_id, from_state, to_state, event_label, detail_json, created_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        order.internal_id.to_string(),
                        ev_from.map(|s| s.as_db_str()),
                        ev_to.as_db_str(),
                        ev_label,
                        ev_detail,
                        now_utc.to_rfc3339(),
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO risk_decisions (decision_id, internal_id, result, rules_json, snapshot_json, override_note, decided_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    decision.decision_id.to_string(),
                    decision.internal_id.to_string(),
                    decision.result,
                    decision.rules_json,
                    decision.snapshot_json,
                    decision.override_note,
                    decision.decided_utc.to_rfc3339(),
                ],
            )?;
            let dec_payload = serde_json::to_string(decision)?;
            let dec_entry = audit::append_entry_checked(
                &tx,
                key_bytes,
                expected.as_ref().map(|(s, h)| (*s, h.as_str())),
                "RISK_DECISION",
                &dec_payload,
                decision.decided_utc,
            )?;
            let ord_payload =
                build_order_audit_payload(order, from_state, final_label, new_version);
            let ord_entry = audit::append_entry_checked(
                &tx,
                key_bytes,
                Some((dec_entry.seq, dec_entry.entry_hash.as_str())),
                "ORDER_ADMISSION",
                &ord_payload,
                now_utc,
            )?;
            tx.commit()?;
            Ok((new_version, ord_entry))
        })();
        let (new_version, entry) = self.mark_integrity_failed_if_audit_err(res)?;
        order.version = new_version;
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
    }

    /// Atomically persists a batch of order transitions in **ONE SQLite transaction + ONE anchor sync**
    /// (used by `HaltController` so cancelling 50 orders takes ~10 ms instead of ~370 ms).
    pub fn save_order_transitions_batch(
        &mut self,
        updates: &mut [(&mut Order, Option<OrderState>, String, String)],
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        if updates.is_empty() {
            return Ok(WriteOutcome::Committed);
        }
        let anchor_policy = self.ensure_writable_integrity()?;
        let key = self.audit_hmac_key.clone();
        let initial_head = self.expected_head.clone();
        let res = (|| -> Result<(Vec<u64>, audit::AuditEntry), StorageError> {
            let key_bytes = key.expose_secret().as_bytes();
            let tx = self.conn.transaction()?;
            let mut running_head = initial_head;
            let mut new_versions = Vec::with_capacity(updates.len());
            let mut last_entry: Option<audit::AuditEntry> = None;

            for (order, from_state, event_label, detail_json) in updates.iter() {
                let new_v = persist_order_in_tx(
                    &tx,
                    order,
                    *from_state,
                    event_label,
                    detail_json,
                    now_utc,
                )?;
                let audit_payload =
                    build_order_audit_payload(order, *from_state, event_label, new_v);
                let entry = audit::append_entry_checked(
                    &tx,
                    key_bytes,
                    running_head.as_ref().map(|(s, h)| (*s, h.as_str())),
                    "ORDER_TRANSITION",
                    &audit_payload,
                    now_utc,
                )?;
                running_head = Some((entry.seq, entry.entry_hash.clone()));
                last_entry = Some(entry);
                new_versions.push(new_v);
            }
            tx.commit()?;
            Ok((new_versions, last_entry.expect("non-empty batch")))
        })();
        let (new_versions, entry) = self.mark_integrity_failed_if_audit_err(res)?;
        for ((order, _, _, _), new_v) in updates.iter_mut().zip(new_versions) {
            order.version = new_v;
        }
        self.expected_head = Some((entry.seq, entry.entry_hash.clone()));
        Ok(self.persist_anchor_nonfatal(&entry, anchor_policy))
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

    /// Verifies the full HMAC-SHA256 audit chain, signed external anchor, non-wiped invariant,
    /// and active-session `expected_head` via the centralized audit validator (R6-2).
    /// Latches `integrity_failed = true` (halting trading) on any `AuditIntegrity` error (R7-2).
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
/// `verify_audit_chain`, and `sync_anchor` (R6-2, R6-3, R7-1).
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
            EXISTS(SELECT 1 FROM flatten_sessions)
        )",
        [],
        |r| r.get(0),
    )?;
    Ok(has_rows != 0)
}

const SELECT_ORDER_COLS: &str =
    "SELECT internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
    account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
    side, product, order_type, validity_json, quantity, filled_quantity,
    price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
    cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
    version, submitted_utc, created_utc, updated_utc";

fn build_order_audit_payload(
    order: &Order,
    from_state: Option<OrderState>,
    event_label: &str,
    new_version: u64,
) -> String {
    serde_json::json!({
        "internal_id": order.internal_id.to_string(),
        "client_tag": order.client_tag.as_str(),
        "broker_order_id": order.broker_order_id,
        "from_state": from_state.map(|s| s.as_db_str()),
        "to_state": order.state.as_db_str(),
        "event": event_label,
        "quantity": order.quantity,
        "filled_quantity": order.filled_quantity,
        "price": order.price.map(|p| p.to_string()),
        "trigger_price": order.trigger_price.map(|p| p.to_string()),
        "in_flight": order.in_flight,
        "cancel_requested": order.cancel_requested,
        "version": new_version,
        "submitted_utc": order.submitted_utc.map(|t| t.to_rfc3339()),
    })
    .to_string()
}

fn upsert_order_row_in_tx(
    tx: &rusqlite::Transaction<'_>,
    order: &Order,
    from_state: Option<OrderState>,
) -> Result<u64, StorageError> {
    let source_json = serde_json::to_string(&order.source)?;
    let validity_json = serde_json::to_string(&order.validity)?;
    let in_flight_json = serde_json::to_string(&order.in_flight)?;
    let mkt_prot_json = order
        .market_protection
        .map(|m| serde_json::to_string(&m))
        .transpose()?;

    if from_state.is_none() {
        tx.execute(
            "INSERT INTO orders (
                internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
                account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
                side, product, order_type, validity_json, quantity, filled_quantity,
                price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
                cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
                version, submitted_utc, created_utc, updated_utc
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22, ?23,
                ?24, ?25, ?26, ?27, ?28,
                ?29, ?30, ?31, ?32
            )",
            params![
                order.internal_id.to_string(),
                order.parent_internal_id.map(|u| u.to_string()),
                order.request_id,
                order.client_tag.as_str(),
                order.broker_order_id,
                order.account_id,
                order.mode.as_db_str(),
                source_json,
                order.role.code().to_string(),
                format!("{:?}", order.exchange),
                order.tradingsymbol,
                order.instrument_token as i64,
                format!("{:?}", order.side),
                format!("{:?}", order.product),
                format!("{:?}", order.order_type),
                validity_json,
                order.quantity as i64,
                order.filled_quantity as i64,
                order.price.map(|p| p.to_string()),
                order.trigger_price.map(|p| p.to_string()),
                mkt_prot_json,
                order.state.as_db_str(),
                in_flight_json,
                i32::from(order.cancel_requested),
                i32::from(order.mod_count),
                order.broker_sub_status,
                order.reject_reason_plain,
                order.reject_reason_raw,
                order.version as i64,
                order.submitted_utc.map(|t| t.to_rfc3339()),
                order.created_utc.to_rfc3339(),
                order.updated_utc.to_rfc3339(),
            ],
        )?;
        Ok(order.version)
    } else {
        let next_v = order.version + 1;
        let updated = tx.execute(
            "UPDATE orders SET
                broker_order_id   = ?1,
                order_type        = ?2,
                validity_json     = ?3,
                quantity          = ?4,
                filled_quantity   = ?5,
                price_dec         = ?6,
                trigger_price_dec = ?7,
                mkt_prot_json     = ?8,
                state             = ?9,
                pending_op_json   = ?10,
                cancel_requested  = ?11,
                mod_count         = ?12,
                broker_sub_status = ?13,
                reject_plain      = ?14,
                reject_raw        = ?15,
                version           = ?16,
                submitted_utc     = COALESCE(submitted_utc, ?17),
                updated_utc       = ?18
             WHERE internal_id = ?19 AND version = ?20",
            params![
                order.broker_order_id,
                format!("{:?}", order.order_type),
                validity_json,
                order.quantity as i64,
                order.filled_quantity as i64,
                order.price.map(|p| p.to_string()),
                order.trigger_price.map(|p| p.to_string()),
                mkt_prot_json,
                order.state.as_db_str(),
                in_flight_json,
                i32::from(order.cancel_requested),
                i32::from(order.mod_count),
                order.broker_sub_status,
                order.reject_reason_plain,
                order.reject_reason_raw,
                next_v as i64,
                order.submitted_utc.map(|t| t.to_rfc3339()),
                order.updated_utc.to_rfc3339(),
                order.internal_id.to_string(),
                order.version as i64,
            ],
        )?;
        if updated == 0 {
            return Err(StorageError::StaleOrderVersion {
                internal_id: order.internal_id,
                expected_version: order.version,
            });
        }
        Ok(next_v)
    }
}

fn persist_order_in_tx(
    tx: &rusqlite::Transaction<'_>,
    order: &Order,
    from_state: Option<OrderState>,
    event_label: &str,
    detail_json: &str,
    now_utc: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let new_version = upsert_order_row_in_tx(tx, order, from_state)?;
    tx.execute(
        "INSERT INTO order_events (internal_id, from_state, to_state, event_label, detail_json, created_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            order.internal_id.to_string(),
            from_state.map(|s| s.as_db_str()),
            order.state.as_db_str(),
            event_label,
            detail_json,
            now_utc.to_rfc3339(),
        ],
    )?;

    Ok(new_version)
}

fn row_to_order(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Order, StorageError>> {
    let internal_id_s: String = r.get(0)?;
    let parent_s: Option<String> = r.get(1)?;
    let request_id: Option<String> = r.get(2)?;
    let client_tag_s: String = r.get(3)?;
    let broker_order_id: Option<String> = r.get(4)?;
    let account_id: String = r.get(5)?;
    let mode_s: String = r.get(6)?;
    let source_json: String = r.get(7)?;
    let role_s: String = r.get(8)?;
    let exchange_s: String = r.get(9)?;
    let tradingsymbol: String = r.get(10)?;
    let instrument_token: i64 = r.get(11)?;
    let side_s: String = r.get(12)?;
    let product_s: String = r.get(13)?;
    let order_type_s: String = r.get(14)?;
    let validity_json: String = r.get(15)?;
    let quantity: i64 = r.get(16)?;
    let filled_quantity: i64 = r.get(17)?;
    let price_s: Option<String> = r.get(18)?;
    let trigger_s: Option<String> = r.get(19)?;
    let mkt_prot_json: Option<String> = r.get(20)?;
    let state_s: String = r.get(21)?;
    let in_flight_json: String = r.get(22)?;
    let cancel_requested: i32 = r.get(23)?;
    let mod_count: i32 = r.get(24)?;
    let broker_sub_status: Option<String> = r.get(25)?;
    let reject_plain: Option<String> = r.get(26)?;
    let reject_raw: Option<String> = r.get(27)?;
    let version: i64 = r.get(28)?;
    let submitted_s: Option<String> = r.get(29)?;
    let created_s: String = r.get(30)?;
    let updated_s: String = r.get(31)?;

    let parsed = (|| -> Result<Order, StorageError> {
        let internal_id =
            Uuid::parse_str(&internal_id_s).map_err(|e| StorageError::Domain(e.to_string()))?;
        let parent_internal_id = parent_s
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|e| StorageError::Domain(e.to_string()))?;
        let client_tag =
            ClientTag::parse(client_tag_s).map_err(|e| StorageError::Domain(e.to_string()))?;
        let mode = match mode_s.as_str() {
            "paper" => TradingMode::Paper,
            "live" => TradingMode::Live,
            other => return Err(StorageError::Domain(format!("invalid mode: {other}"))),
        };
        let source: OrderSource = serde_json::from_str(&source_json)?;
        let role = role_s
            .chars()
            .next()
            .and_then(OrderRole::from_code)
            .ok_or_else(|| StorageError::Domain(format!("invalid role: {role_s}")))?;
        let exchange = match exchange_s.as_str() {
            "NSE" => Exchange::NSE,
            "BSE" => Exchange::BSE,
            "NFO" => Exchange::NFO,
            "BFO" => Exchange::BFO,
            "CDS" => Exchange::CDS,
            "MCX" => Exchange::MCX,
            other => return Err(StorageError::Domain(format!("invalid exchange: {other}"))),
        };
        let side = match side_s.as_str() {
            "Buy" => Side::Buy,
            "Sell" => Side::Sell,
            other => return Err(StorageError::Domain(format!("invalid side: {other}"))),
        };
        let product = match product_s.as_str() {
            "CNC" => Product::CNC,
            "MIS" => Product::MIS,
            "NRML" => Product::NRML,
            other => return Err(StorageError::Domain(format!("invalid product: {other}"))),
        };
        let order_type = match order_type_s.as_str() {
            "Market" => OrderType::Market,
            "Limit" => OrderType::Limit,
            "StopLossLimit" => OrderType::StopLossLimit,
            "StopLossMarket" => OrderType::StopLossMarket,
            other => return Err(StorageError::Domain(format!("invalid order_type: {other}"))),
        };
        let validity: Validity = serde_json::from_str(&validity_json)?;
        let price = price_s
            .as_deref()
            .map(Price::from_str_exact)
            .transpose()
            .map_err(StorageError::Domain)?;
        let trigger_price = trigger_s
            .as_deref()
            .map(Price::from_str_exact)
            .transpose()
            .map_err(StorageError::Domain)?;
        let market_protection: Option<MarketProtection> = mkt_prot_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let state = OrderState::from_db_str(&state_s).map_err(StorageError::Domain)?;
        let in_flight: InFlightOps = serde_json::from_str(&in_flight_json)?;
        let submitted_utc = submitted_s
            .as_deref()
            .map(DateTime::parse_from_rfc3339)
            .transpose()
            .map_err(|e| StorageError::Domain(e.to_string()))?
            .map(|dt| dt.with_timezone(&Utc));
        let created_utc = DateTime::parse_from_rfc3339(&created_s)
            .map_err(|e| StorageError::Domain(e.to_string()))?
            .with_timezone(&Utc);
        let updated_utc = DateTime::parse_from_rfc3339(&updated_s)
            .map_err(|e| StorageError::Domain(e.to_string()))?
            .with_timezone(&Utc);

        Ok(Order {
            internal_id,
            parent_internal_id,
            request_id,
            client_tag,
            broker_order_id,
            account_id,
            mode,
            source,
            role,
            exchange,
            tradingsymbol,
            instrument_token: instrument_token as u64,
            side,
            product,
            order_type,
            validity,
            quantity: quantity as u64,
            filled_quantity: filled_quantity as u64,
            price,
            trigger_price,
            market_protection,
            state,
            in_flight,
            cancel_requested: cancel_requested != 0,
            mod_count: mod_count as u8,
            broker_sub_status,
            reject_reason_plain: reject_plain,
            reject_reason_raw: reject_raw,
            version: version as u64,
            submitted_utc,
            created_utc,
            updated_utc,
        })
    })();

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{FileAuditAnchor, InMemoryAuditAnchor};
    use om_domain::OrderEvent;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn test_key() -> SecretString {
        SecretString::new("test-hmac-key-256")
    }

    fn sample_account(halted: bool) -> AccountRecord {
        AccountRecord {
            account_id: "puneet-main".into(),
            label: "Puneet Primary".into(),
            color_hex: "#38bdf8".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("500000.00").unwrap(),
            is_halted: halted,
            halt_reason: None,
            updated_utc: Utc::now(),
        }
    }

    #[test]
    fn open_orders_are_scoped_to_account_and_mode_and_exclude_closed_ones() {
        let mut ledger = Ledger::open_in_memory(test_key(), None).unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let now = Utc::now();
        let live = make_live_order(&mut ledger, "OPEN1", 10, now);
        let mut closed = make_live_order(&mut ledger, "DONE1", 10, now);
        closed
            .apply(
                OrderEvent::ClosedZeroFill {
                    broker_order_id: Some("DONE1".into()),
                    plain_reason: "Cancelled".into(),
                    raw_reason: None,
                },
                now,
            )
            .unwrap();
        ledger
            .save_order_transition(
                &mut closed,
                Some(OrderState::Acknowledged),
                "Closed",
                "{}",
                now,
            )
            .unwrap();

        let open = ledger
            .load_open_orders(&live.account_id, live.mode)
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].internal_id, live.internal_id);
        let other_mode = match live.mode {
            TradingMode::Paper => TradingMode::Live,
            TradingMode::Live => TradingMode::Paper,
        };
        assert!(ledger
            .load_open_orders(&live.account_id, other_mode)
            .unwrap()
            .is_empty());
        assert!(ledger
            .load_open_orders("nobody", live.mode)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn admission_snapshot_is_the_first_approval_whatever_is_decided_later() {
        let mut ledger = Ledger::open_in_memory(test_key(), None).unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let order = make_live_order(&mut ledger, "ADM1", 10, Utc::now());
        for (result, snapshot) in [("WARN", "1"), ("PASS", "2"), ("PASS", "3"), ("BLOCK", "4")] {
            ledger
                .record_risk_decision(&RiskDecisionRecord {
                    decision_id: Uuid::now_v7(),
                    internal_id: order.internal_id,
                    result: result.into(),
                    rules_json: "[]".into(),
                    snapshot_json: snapshot.into(),
                    override_note: None,
                    decided_utc: Utc::now(),
                })
                .unwrap();
        }
        let id = order.internal_id;
        assert_eq!(
            ledger.load_admission_snapshot(id).unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(
            ledger.load_latest_decision_snapshot(id).unwrap().as_deref(),
            Some("4")
        );
        assert_eq!(
            ledger.load_admission_snapshot(Uuid::now_v7()).unwrap(),
            None
        );
    }

    fn make_live_order(
        ledger: &mut Ledger,
        broker_id: &str,
        qty: u64,
        now: DateTime<Utc>,
    ) -> Order {
        let mut order = Order::new_draft(
            "puneet-main",
            TradingMode::Paper,
            OrderSource::Cli,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderType::Limit,
            Validity::Day,
            qty,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            None,
            None,
            now,
        )
        .unwrap();
        ledger
            .save_order_transition(&mut order, None, "Draft", "{}", now)
            .unwrap();
        order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        ledger
            .save_order_transition(
                &mut order,
                Some(OrderState::RiskCheck),
                "Submitting",
                "{}",
                now,
            )
            .unwrap();
        order
            .apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: broker_id.into(),
                    sub_status: Some("OPEN".into()),
                },
                now,
            )
            .unwrap();
        ledger
            .save_order_transition(
                &mut order,
                Some(OrderState::Submitting),
                "Acknowledged",
                "{}",
                now,
            )
            .unwrap();
        order
    }

    struct FlakyAnchor {
        fail: Arc<AtomicBool>,
        fail_load_io: Arc<AtomicBool>,
        inner: InMemoryAuditAnchor,
    }
    impl AuditAnchorStore for FlakyAnchor {
        fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(AnchorStoreError::Io("disk full".into()));
            }
            self.inner.save_anchor(anchor)
        }
        fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
            if self.fail_load_io.load(Ordering::SeqCst) {
                return Err(AnchorStoreError::Io("temporary I/O error".into()));
            }
            self.inner.load_anchor()
        }
        fn quarantine_malformed_anchor(
            &self,
            _suffix: &str,
        ) -> Result<Option<String>, AnchorStoreError> {
            Ok(None)
        }
    }

    #[test]
    fn blocker_8_and_9_halt_unknown_account_fails_and_upsert_preserves_halt() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        let now = Utc::now();

        assert!(matches!(
            ledger.set_account_halted("nonexistent", true, Some("test"), now),
            Err(StorageError::AccountNotFound(_))
        ));
        let audit_count: i64 = ledger
            .connection()
            .query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(audit_count, 0);

        ledger.upsert_account(&sample_account(false)).unwrap();
        ledger
            .set_account_halted("puneet-main", true, Some("daily loss"), now)
            .unwrap();
        assert!(ledger.is_account_halted("puneet-main").unwrap());

        let mut refreshed = sample_account(false);
        refreshed.bod_capital = Money::from_str_exact("600000.00").unwrap();
        ledger.upsert_account(&refreshed).unwrap();
        assert!(ledger.is_account_halted("puneet-main").unwrap());
    }

    #[test]
    fn round3_multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let now = Utc::now();

        // Case 1: Order update says 100 filled, then individual trades of 40 and 60 arrive.
        let mut o1 = make_live_order(&mut ledger, "B-FULL", 100, now);
        let mut stale_o1 = o1.clone();
        o1.apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-FULL".into(),
                cumulative_filled: 100,
            },
            now,
        )
        .unwrap();

        let wrong_order_fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: Uuid::now_v7(),
            broker_order_id: "B-FULL".into(),
            broker_trade_id: "T-WRONG".into(),
            qty: 40,
            price: Price::from_str_exact("1500").unwrap(),
            est_charges: Money::ZERO,
            actual_charges: None,
            filled_utc: now,
        };
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut o1,
                OrderState::Acknowledged,
                "Fill1",
                "{}",
                &wrong_order_fill,
                now
            ),
            Err(StorageError::FillOrderMismatch(_))
        ));

        let t1 = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: o1.internal_id,
            broker_order_id: "B-FULL".into(),
            broker_trade_id: "T-40".into(),
            qty: 40,
            price: Price::from_str_exact("1499.50").unwrap(),
            est_charges: Money::from_str_exact("8.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o1,
                    OrderState::Acknowledged,
                    "Fill40",
                    "{}",
                    &t1,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied {
                write: WriteOutcome::Committed,
                fills: FillCompleteness::Incomplete { missing: 60 },
            }
        );

        // Phase 1B shortfall query finds o1 missing 60 shares.
        let shortfalls = ledger.find_orders_with_fill_shortfall().unwrap();
        assert_eq!(shortfalls.len(), 1);
        assert_eq!(shortfalls[0].order.internal_id, o1.internal_id);
        assert_eq!(shortfalls[0].recorded_fills_qty, 40);
        assert_eq!(shortfalls[0].missing_qty, 60);

        // R4-1 (Round 5): Same price with different trailing-zero formatting ("1499.50" vs "1499.5")
        // MUST be treated as DuplicateIgnored, NOT ConflictingDuplicateFill.
        let mut t1_reformatted = t1.clone();
        t1_reformatted.price = Price::from_str_exact("1499.5").unwrap();
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o1,
                    OrderState::Filled,
                    "Fill40DupFormat",
                    "{}",
                    &t1_reformatted,
                    now
                )
                .unwrap(),
            FillWriteOutcome::DuplicateIgnored
        );

        let t2 = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: o1.internal_id,
            broker_order_id: "B-FULL".into(),
            broker_trade_id: "T-60".into(),
            qty: 60,
            price: Price::from_str_exact("1500.00").unwrap(),
            est_charges: Money::from_str_exact("10.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o1,
                    OrderState::Filled,
                    "Fill60",
                    "{}",
                    &t2,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied {
                write: WriteOutcome::Committed,
                fills: FillCompleteness::Complete,
            }
        );
        assert!(ledger.find_orders_with_fill_shortfall().unwrap().is_empty());

        // Duplicate replay with identical qty & price is ignored
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o1,
                    OrderState::Filled,
                    "Fill60Dup",
                    "{}",
                    &t2,
                    now
                )
                .unwrap(),
            FillWriteOutcome::DuplicateIgnored
        );

        // R4-1: Conflicting duplicate trade_id (different price or qty) MUST return ConflictingDuplicateFill!
        let mut t2_bad_price = t2.clone();
        t2_bad_price.price = Price::from_str_exact("1505.00").unwrap();
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut o1,
                OrderState::Filled,
                "Fill60ConflictPrice",
                "{}",
                &t2_bad_price,
                now
            ),
            Err(StorageError::ConflictingDuplicateFill { .. })
        ));
        let mut t2_bad_qty = t2.clone();
        t2_bad_qty.qty = 55;
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut o1,
                OrderState::Filled,
                "Fill60ConflictQty",
                "{}",
                &t2_bad_qty,
                now
            ),
            Err(StorageError::ConflictingDuplicateFill { .. })
        ));

        // Over-fill (sum 105 > 100) MUST fail & roll back!
        let t_over = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: o1.internal_id,
            broker_order_id: "B-FULL".into(),
            broker_trade_id: "T-OVER".into(),
            qty: 5,
            price: Price::from_str_exact("1500.00").unwrap(),
            est_charges: Money::ZERO,
            actual_charges: None,
            filled_utc: now,
        };
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut o1,
                OrderState::Filled,
                "OverFill",
                "{}",
                &t_over,
                now
            ),
            Err(StorageError::FillQuantityExceedsOrder {
                fills_sum: 105,
                order_filled: 100
            })
        ));

        // Stale copy rejected by optimistic version guard
        assert!(matches!(
            ledger.save_order_transition(
                &mut stale_o1,
                Some(OrderState::Acknowledged),
                "Stale",
                "{}",
                now
            ),
            Err(StorageError::StaleOrderVersion {
                expected_version: 3,
                ..
            })
        ));

        // Case 2: IOC order closes PartiallyCancelled with 40 filled, from trades of 15 and 25.
        let mut o2 = make_live_order(&mut ledger, "B-IOC", 100, now);
        o2.apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "B-IOC".into(),
                cumulative_filled: 40,
                reason: "IOC partial".into(),
            },
            now,
        )
        .unwrap();

        let ioc1 = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: o2.internal_id,
            broker_order_id: "B-IOC".into(),
            broker_trade_id: "T-IOC-15".into(),
            qty: 15,
            price: Price::from_str_exact("1500.00").unwrap(),
            est_charges: Money::from_str_exact("3.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o2,
                    OrderState::Acknowledged,
                    "Ioc15",
                    "{}",
                    &ioc1,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied {
                write: WriteOutcome::Committed,
                fills: FillCompleteness::Incomplete { missing: 25 },
            }
        );
        let shortfalls_ioc = ledger.find_orders_with_fill_shortfall().unwrap();
        assert_eq!(shortfalls_ioc.len(), 1);
        assert_eq!(shortfalls_ioc[0].order.internal_id, o2.internal_id);
        assert_eq!(shortfalls_ioc[0].recorded_fills_qty, 15);
        assert_eq!(shortfalls_ioc[0].missing_qty, 25);

        let ioc2 = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: o2.internal_id,
            broker_order_id: "B-IOC".into(),
            broker_trade_id: "T-IOC-25".into(),
            qty: 25,
            price: Price::from_str_exact("1500.25").unwrap(),
            est_charges: Money::from_str_exact("5.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut o2,
                    OrderState::PartiallyCancelled,
                    "Ioc25",
                    "{}",
                    &ioc2,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied {
                write: WriteOutcome::Committed,
                fills: FillCompleteness::Complete,
            }
        );
        assert!(ledger.find_orders_with_fill_shortfall().unwrap().is_empty());
    }

    #[test]
    fn round3_audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor() {
        let dir = std::env::temp_dir().join(format!("om_trunc_test_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();

        // 1) Create 3 audit rows (account upsert, halt, resume) -> anchor at seq=3.
        {
            let mut ledger = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            ledger.upsert_account(&sample_account(false)).unwrap();
            ledger
                .set_account_halted("puneet-main", true, Some("drill"), now)
                .unwrap();
            ledger
                .set_account_halted("puneet-main", false, Some("clear"), now)
                .unwrap();

            // Mid-session truncation: delete rows 2..=3 -> ordinary write MUST fail closed (R4-3),
            // latch integrity_failed, make is_account_halted return true, and NOT overwrite the anchor!
            ledger
                .connection()
                .execute("DELETE FROM audit_log WHERE seq >= 2", [])
                .unwrap();
            assert!(!ledger.is_integrity_failed());
            assert!(matches!(
                ledger.set_account_halted("puneet-main", true, Some("after trunc"), now),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert!(ledger.is_integrity_failed());
            assert!(ledger.is_account_halted("puneet-main").unwrap());
            assert!(matches!(
                ledger.verify_audit_chain(),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert!(matches!(
                ledger.sync_anchor(),
                Err(StorageError::AuditIntegrity(_))
            ));
            let untouched_anchor = FileAuditAnchor::new(&anchor_path)
                .load_anchor()
                .unwrap()
                .unwrap();
            assert_eq!(untouched_anchor.seq, 3);
        }

        // 2) Reopening the truncated DB MUST FAIL BEFORE ANY WRITE (cannot overwrite anchor)!
        let reopen_trunc = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        );
        assert!(matches!(reopen_trunc, Err(StorageError::AuditIntegrity(_))));

        // 3) Clean DB + wrong HMAC key MUST FAIL on open!
        let db2 = dir.join("ledger2.db");
        let anchor2 = dir.join("audit2.anchor");
        {
            let mut l2 =
                Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
            l2.upsert_account(&sample_account(false)).unwrap();
            l2.set_account_halted("puneet-main", true, Some("h"), now)
                .unwrap();
        }
        let wrong_key = Ledger::open(
            &db2,
            SecretString::new("WRONG-KEY"),
            Box::new(FileAuditAnchor::new(&anchor2)),
        );
        assert!(matches!(wrong_key, Err(StorageError::AuditIntegrity(_))));

        // 4) Crash between DB commit (seq=2) and anchor save (anchor still validly signed at seq=1):
        // Reopening MUST SUCCEED and sync_anchor() advances cleanly from 1 -> 2!
        let db3 = dir.join("ledger3.db");
        let anchor3 = dir.join("audit3.anchor");
        {
            let mut l3 =
                Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))).unwrap();
            l3.upsert_account(&sample_account(false)).unwrap();
            let saved_anchor_seq1 = std::fs::read_to_string(&anchor3).unwrap();
            l3.set_account_halted("puneet-main", true, Some("halt"), now)
                .unwrap();
            // Simulate crash before anchor update by restoring valid signed anchor at seq=1
            std::fs::write(&anchor3, saved_anchor_seq1).unwrap();
        }
        {
            let mut l3_reopen =
                Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))).unwrap();
            assert!(l3_reopen.verify_audit_chain().is_ok());
            l3_reopen.sync_anchor().unwrap();
            let head_anchor = FileAuditAnchor::new(&anchor3)
                .load_anchor()
                .unwrap()
                .unwrap();
            assert_eq!(head_anchor.seq, 2);
        }

        // 5) Deleted anchor file fails Ledger::open; explicit operator recovery logs AUDIT_ANCHOR_RECOVERED and re-anchors!
        std::fs::remove_file(&anchor3).unwrap();
        assert!(matches!(
            Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3)),),
            Err(StorageError::AuditIntegrity(_))
        ));
        let mut recovered = Ledger::operator_recover_missing_anchor(
            &db3,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor3)),
            "restored from Time Machine backup",
            now,
        )
        .unwrap();
        assert!(recovered.verify_audit_chain().is_ok());
        let (rec_seq, rec_event_type, rec_payload): (i64, String, String) = recovered
            .connection()
            .query_row(
                "SELECT seq, event_type, payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(rec_seq, 3);
        assert_eq!(rec_event_type, "AUDIT_ANCHOR_RECOVERED");
        assert!(rec_payload.contains("restored from Time Machine backup"));
        let rec_anchor = FileAuditAnchor::new(&anchor3)
            .load_anchor()
            .unwrap()
            .unwrap();
        assert_eq!(rec_anchor.seq, 3);

        // 6) Wiping the entire audit_log PLUS deleting the anchor file on a non-empty DB MUST fail open & recovery!
        drop(recovered);
        {
            let raw = Connection::open(&db3).unwrap();
            raw.execute("DELETE FROM audit_log", []).unwrap();
        }
        std::fs::remove_file(&anchor3).unwrap();
        assert!(matches!(
            Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(matches!(
            Ledger::operator_recover_missing_anchor(
                &db3,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor3)),
                "cannot recover wiped log",
                now,
            ),
            Err(StorageError::AuditIntegrity(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round5_sync_anchor_rejects_tail_deletion_when_anchor_is_behind_expected_head() {
        let now = Utc::now();
        let make_behind_truncated = || {
            let fail = Arc::new(AtomicBool::new(false));
            let fail_load_io = Arc::new(AtomicBool::new(false));
            let anchor = Box::new(FlakyAnchor {
                fail: Arc::clone(&fail),
                fail_load_io,
                inner: InMemoryAuditAnchor::default(),
            });
            let mut ledger = Ledger::open_in_memory(test_key(), Some(anchor)).unwrap();
            // Row 1 committed & anchored at seq=1.
            assert_eq!(
                ledger.upsert_account(&sample_account(false)).unwrap(),
                WriteOutcome::Committed
            );
            // Simulate external anchor failure for rows 2 and 3 -> anchor stays at seq=1 while expected_head is seq=3.
            fail.store(true, Ordering::SeqCst);
            assert!(matches!(
                ledger
                    .set_account_halted("puneet-main", true, Some("h1"), now)
                    .unwrap(),
                WriteOutcome::CommittedAnchorPending { .. }
            ));
            assert!(matches!(
                ledger
                    .set_account_halted("puneet-main", false, Some("r1"), now)
                    .unwrap(),
                WriteOutcome::CommittedAnchorPending { .. }
            ));
            assert!(!ledger.is_account_halted("puneet-main").unwrap());
            // Attacker deletes row 3 of 3 while anchor is still at seq=1, then disk recovers.
            ledger
                .connection()
                .execute("DELETE FROM audit_log WHERE seq = 3", [])
                .unwrap();
            fail.store(false, Ordering::SeqCst);
            ledger
        };

        // Path A (R6-2 + R7-2): verify_audit_chain() independently rejects the deleted tail and latches halt!
        let mut l_verify = make_behind_truncated();
        assert!(matches!(
            l_verify.verify_audit_chain(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(l_verify.is_integrity_failed());
        assert!(l_verify.is_account_halted("puneet-main").unwrap());

        // Path B (R5-4): sync_anchor() independently rejects the deleted tail and latches halt!
        let mut l_sync = make_behind_truncated();
        assert!(matches!(
            l_sync.sync_anchor(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(l_sync.is_integrity_failed());
        assert!(l_sync.is_account_halted("puneet-main").unwrap());
    }

    #[test]
    fn round6_corrupted_anchor_latches_integrity_failure_and_blocks_overwrite() {
        let dir = std::env::temp_dir().join(format!("om_corrupt_anchor_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();

        // Case 1: Malformed anchor detected by sync_anchor() latches integrity_failed and blocks later writes.
        {
            let mut ledger = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            ledger.upsert_account(&sample_account(false)).unwrap();
            assert!(!ledger.is_account_halted("puneet-main").unwrap());

            let corrupt_payload = "{corrupted anchor json";
            std::fs::write(&anchor_path, corrupt_payload).unwrap();

            assert!(matches!(
                ledger.sync_anchor(),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert!(ledger.is_integrity_failed());
            assert!(ledger.is_account_halted("puneet-main").unwrap());

            // Subsequent ordinary write MUST be blocked and MUST NOT overwrite the corrupted anchor!
            assert!(matches!(
                ledger.set_account_halted("puneet-main", true, Some("after corrupt"), now),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert_eq!(
                std::fs::read_to_string(&anchor_path).unwrap(),
                corrupt_payload
            );
        }

        // Case 2: Reopening refuses the malformed anchor with AuditIntegrity.
        assert!(matches!(
            Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path))
            ),
            Err(StorageError::AuditIntegrity(_))
        ));

        // Case 3: Even without calling sync_anchor() first, a direct ordinary write detects
        // the malformed anchor, latches integrity_failed, and leaves the evidence untouched.
        let db2 = dir.join("ledger2.db");
        let anchor2 = dir.join("audit2.anchor");
        {
            let mut l2 =
                Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
            l2.upsert_account(&sample_account(false)).unwrap();
            let corrupt_payload = "not-json-at-all";
            std::fs::write(&anchor2, corrupt_payload).unwrap();

            assert!(matches!(
                l2.set_account_halted("puneet-main", true, Some("direct write"), now),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert!(l2.is_integrity_failed());
            assert!(l2.is_account_halted("puneet-main").unwrap());
            assert_eq!(std::fs::read_to_string(&anchor2).unwrap(), corrupt_payload);
        }

        // Case 4: Transient AnchorStoreError::Io on load_anchor during sync_anchor() returns
        // StorageError::Anchor WITHOUT latching integrity_failed, allowing clean recovery!
        let fail_save = Arc::new(AtomicBool::new(false));
        let fail_load = Arc::new(AtomicBool::new(false));
        let mut l3 = Ledger::open_in_memory(
            test_key(),
            Some(Box::new(FlakyAnchor {
                fail: Arc::clone(&fail_save),
                fail_load_io: Arc::clone(&fail_load),
                inner: InMemoryAuditAnchor::default(),
            })),
        )
        .unwrap();
        l3.upsert_account(&sample_account(false)).unwrap();
        fail_load.store(true, Ordering::SeqCst);
        assert!(matches!(l3.sync_anchor(), Err(StorageError::Anchor(_))));
        assert!(!l3.is_integrity_failed());
        fail_load.store(false, Ordering::SeqCst);
        l3.sync_anchor().unwrap();
        assert!(l3.verify_audit_chain().is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round7_1_transient_sqlite_error_does_not_latch_integrity_failure() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        let now = Utc::now();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let mut order = make_live_order(&mut ledger, "B-DISK", 50, now);

        // Simulate transient SQLite write failure on audit_log (e.g., full disk).
        ledger
            .connection()
            .execute(
                "CREATE TRIGGER fail_audit_insert BEFORE INSERT ON audit_log
                 BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
                [],
            )
            .unwrap();

        assert!(matches!(
            ledger.set_account_halted("puneet-main", true, Some("during fault"), now),
            Err(StorageError::Sqlite(_))
        ));
        assert!(!ledger.is_integrity_failed());
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        order
            .apply(
                OrderEvent::TradeFill {
                    broker_order_id: "B-DISK".into(),
                    cumulative_filled: 50,
                },
                now,
            )
            .unwrap();
        let fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: "B-DISK".into(),
            broker_trade_id: "T-DISK-50".into(),
            qty: 50,
            price: Price::from_str_exact("1500.00").unwrap(),
            est_charges: Money::from_str_exact("5.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut order,
                OrderState::Acknowledged,
                "FillDuringFault",
                "{}",
                &fill,
                now
            ),
            Err(StorageError::Sqlite(_))
        ));
        assert!(!ledger.is_integrity_failed());

        // Clear simulated disk fault -> fill and verification MUST succeed without restart!
        ledger
            .connection()
            .execute("DROP TRIGGER fail_audit_insert", [])
            .unwrap();
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut order,
                    OrderState::Acknowledged,
                    "FillAfterFault",
                    "{}",
                    &fill,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied {
                write: WriteOutcome::Committed,
                fills: FillCompleteness::Complete,
            }
        );
        assert!(ledger.verify_audit_chain().is_ok());
    }

    #[test]
    fn round7_2_verify_audit_chain_tampering_latches_halt_and_blocks_writes() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        let now = Utc::now();
        ledger.upsert_account(&sample_account(false)).unwrap();
        ledger
            .set_account_halted("puneet-main", true, Some("h"), now)
            .unwrap();
        ledger
            .set_account_halted("puneet-main", false, Some("r"), now)
            .unwrap();
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        // Tamper with audit row 1 mid-session (expected_head at seq=3 is unchanged!).
        ledger
            .connection()
            .execute(
                "UPDATE audit_log SET payload_json = '{\"tampered\":true}' WHERE seq = 1",
                [],
            )
            .unwrap();

        // verify_audit_chain() MUST fail, latch integrity_failed, halt trading, and block subsequent writes!
        assert!(matches!(
            ledger.verify_audit_chain(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("puneet-main").unwrap());
        assert!(matches!(
            ledger.set_account_halted("puneet-main", false, Some("should block"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn round7_3_unreadable_anchor_dir_is_transient_io_not_deleted_anchor() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let dir = std::env::temp_dir().join(format!("om_perm_anchor_{}", Uuid::now_v7()));
        let anchor_dir = dir.join("anchors");
        std::fs::create_dir_all(&anchor_dir).unwrap();
        let _restore = RestoreMode(anchor_dir.clone());
        let db_path = dir.join("ledger.db");
        let anchor_path = anchor_dir.join("audit.anchor");

        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        // Make anchor folder unreadable -> MUST be reported as transient Anchor I/O error, NOT MissingAnchor!
        std::fs::set_permissions(&anchor_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        assert!(matches!(ledger.sync_anchor(), Err(StorageError::Anchor(_))));
        assert!(!ledger.is_integrity_failed());
        assert!(matches!(
            ledger.verify_audit_chain(),
            Err(StorageError::Anchor(_))
        ));
        assert!(!ledger.is_integrity_failed());
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        // Restore permissions -> verification and sync recover cleanly!
        std::fs::set_permissions(&anchor_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        ledger.sync_anchor().unwrap();
        assert!(ledger.verify_audit_chain().is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round7_4_zero_byte_anchor_recovery_quarantines_evidence_and_audits() {
        let dir = std::env::temp_dir().join(format!("om_zero_anchor_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();

        {
            let mut ledger = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            ledger.upsert_account(&sample_account(false)).unwrap();
            ledger
                .set_account_halted("puneet-main", true, Some("h"), now)
                .unwrap();
        }

        // Simulate power cut leaving a zero-byte anchor file.
        std::fs::write(&anchor_path, b"").unwrap();
        assert!(matches!(
            Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path))
            ),
            Err(StorageError::AuditIntegrity(_))
        ));

        // Explicit operator recovery verifies the intact HMAC chain, moves the 0-byte anchor aside as evidence,
        // records AUDIT_ANCHOR_RECOVERED with the quarantine path, and writes a fresh signed anchor.
        let mut recovered = Ledger::operator_recover_missing_anchor(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
            "power cut left 0-byte anchor",
            now,
        )
        .unwrap();
        assert!(recovered.verify_audit_chain().is_ok());

        let (rec_seq, rec_event, rec_payload): (i64, String, String) = recovered
            .connection()
            .query_row(
                "SELECT seq, event_type, payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(rec_seq, 3);
        assert_eq!(rec_event, "AUDIT_ANCHOR_RECOVERED");
        let parsed: serde_json::Value = serde_json::from_str(&rec_payload).unwrap();
        assert_eq!(parsed["recovery_kind"], "malformed_anchor");
        let quarantined = parsed["quarantined_anchor_path"]
            .as_str()
            .expect("quarantined_anchor_path must be recorded");
        assert!(std::path::Path::new(quarantined).exists());
        assert_eq!(std::fs::read(quarantined).unwrap(), b"");

        drop(recovered);
        let mut reopened = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        assert!(reopened.verify_audit_chain().is_ok());

        // If the DB itself is tampered AND the anchor is malformed, recovery MUST fail and NOT move the anchor!
        let db2 = dir.join("ledger2.db");
        let anchor2 = dir.join("audit2.anchor");
        {
            let mut l2 =
                Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
            l2.upsert_account(&sample_account(false)).unwrap();
            l2.connection()
                .execute(
                    "UPDATE audit_log SET payload_json = '{\"bad\":1}' WHERE seq = 1",
                    [],
                )
                .unwrap();
        }
        std::fs::write(&anchor2, b"corrupt").unwrap();
        assert!(matches!(
            Ledger::operator_recover_missing_anchor(
                &db2,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor2)),
                "must fail on tampered DB",
                now,
            ),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert_eq!(std::fs::read(&anchor2).unwrap(), b"corrupt");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round8_1_binary_non_utf8_anchor_latches_blocks_and_recovers_with_evidence() {
        let dir = std::env::temp_dir().join(format!("om_bin_anchor_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();
        let binary_corrupt: &[u8] = &[0xFF, 0xFE, 0x00, 0xFF];

        {
            let mut ledger = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            ledger.upsert_account(&sample_account(false)).unwrap();
            assert!(!ledger.is_account_halted("puneet-main").unwrap());

            // Replace anchor with invalid UTF-8 binary bytes.
            std::fs::write(&anchor_path, binary_corrupt).unwrap();

            // Ordinary write MUST fail with AuditIntegrity, latch halt, and preserve binary evidence!
            assert!(matches!(
                ledger.set_account_halted("puneet-main", true, Some("after bin corrupt"), now),
                Err(StorageError::AuditIntegrity(_))
            ));
            assert!(ledger.is_integrity_failed());
            assert!(ledger.is_account_halted("puneet-main").unwrap());
            assert_eq!(std::fs::read(&anchor_path).unwrap(), binary_corrupt);
        }

        // Open refuses binary corruption with AuditIntegrity.
        assert!(matches!(
            Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path))
            ),
            Err(StorageError::AuditIntegrity(_))
        ));

        // Operator recovery quarantines the exact binary evidence and re-anchors cleanly.
        let mut recovered = Ledger::operator_recover_missing_anchor(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
            "binary corruption on anchor",
            now,
        )
        .unwrap();
        assert!(recovered.verify_audit_chain().is_ok());
        let payload: String = recovered
            .connection()
            .query_row(
                "SELECT payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["recovery_kind"], "malformed_anchor");
        let quarantined = parsed["quarantined_anchor_path"].as_str().unwrap();
        assert_eq!(std::fs::read(quarantined).unwrap(), binary_corrupt);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round8_2_invalid_sqlite_column_type_in_audit_log_latches_halt_and_blocks_writes() {
        let now = Utc::now();

        // Case A: BLOB placed in row 1's TEXT `payload_json` -> verify_audit_chain MUST return
        // AuditIntegrity (not Sqlite), latch halt, and block subsequent writes!
        let mut l1 =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        l1.upsert_account(&sample_account(false)).unwrap();
        l1.set_account_halted("puneet-main", true, Some("h"), now)
            .unwrap();
        l1.set_account_halted("puneet-main", false, Some("r"), now)
            .unwrap();
        assert!(!l1.is_account_halted("puneet-main").unwrap());

        l1.connection()
            .execute(
                "UPDATE audit_log SET payload_json = X'DEADBEEF' WHERE seq = 1",
                [],
            )
            .unwrap();

        assert!(matches!(
            l1.verify_audit_chain(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(l1.is_integrity_failed());
        assert!(l1.is_account_halted("puneet-main").unwrap());
        assert!(matches!(
            l1.set_account_halted("puneet-main", false, Some("must block"), now),
            Err(StorageError::AuditIntegrity(_))
        ));

        // Case B: BLOB placed in latest row's `entry_hash` -> direct write's head check MUST
        // also classify InvalidColumnType as AuditIntegrity and latch halt!
        let mut l2 =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        l2.upsert_account(&sample_account(false)).unwrap();
        l2.connection()
            .execute(
                "UPDATE audit_log SET entry_hash = X'01020304' WHERE seq = 1",
                [],
            )
            .unwrap();
        assert!(matches!(
            l2.set_account_halted("puneet-main", true, Some("head blob"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(l2.is_integrity_failed());
        assert!(l2.is_account_halted("puneet-main").unwrap());
    }

    #[test]
    fn round8_3_anchor_read_io_failure_defers_replacement_without_overwriting_anchor() {
        let fail_save = Arc::new(AtomicBool::new(false));
        let fail_load = Arc::new(AtomicBool::new(false));
        let shared_inner = Arc::new(InMemoryAuditAnchor::default());

        struct SharedFlakyAnchor {
            fail_save: Arc<AtomicBool>,
            fail_load: Arc<AtomicBool>,
            inner: Arc<InMemoryAuditAnchor>,
        }
        impl AuditAnchorStore for SharedFlakyAnchor {
            fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
                if self.fail_save.load(Ordering::SeqCst) {
                    return Err(AnchorStoreError::Io("disk full".into()));
                }
                self.inner.save_anchor(anchor)
            }
            fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
                if self.fail_load.load(Ordering::SeqCst) {
                    return Err(AnchorStoreError::Io("transient read error".into()));
                }
                self.inner.load_anchor()
            }
            fn quarantine_malformed_anchor(
                &self,
                suffix: &str,
            ) -> Result<Option<String>, AnchorStoreError> {
                self.inner.quarantine_malformed_anchor(suffix)
            }
        }

        let mut ledger = Ledger::open_in_memory(
            test_key(),
            Some(Box::new(SharedFlakyAnchor {
                fail_save: Arc::clone(&fail_save),
                fail_load: Arc::clone(&fail_load),
                inner: Arc::clone(&shared_inner),
            })),
        )
        .unwrap();
        let now = Utc::now();

        // Row 1 commits and anchors at seq=1.
        assert_eq!(
            ledger.upsert_account(&sample_account(false)).unwrap(),
            WriteOutcome::Committed
        );
        assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 1);

        // Anchor read fails transiently while anchor write remains operational!
        fail_load.store(true, Ordering::SeqCst);
        let outcome = ledger
            .set_account_halted("puneet-main", true, Some("during read fault"), now)
            .unwrap();
        // SQLite commits cleanly, does NOT latch integrity_failed, returns CommittedAnchorPending,
        // AND does NOT overwrite the unverified seq=1 anchor!
        assert!(matches!(
            outcome,
            WriteOutcome::CommittedAnchorPending { .. }
        ));
        assert!(!ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("puneet-main").unwrap());
        assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 1);

        // Once anchor reads recover, sync_anchor verifies seq=1 anchor + chain + expected_head (seq=2)
        // and cleanly advances the external anchor to seq=2.
        fail_load.store(false, Ordering::SeqCst);
        ledger.sync_anchor().unwrap();
        assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 2);
        assert!(ledger.verify_audit_chain().is_ok());
    }

    #[test]
    fn round8_4_dropped_audit_table_latches_halt() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        // Drop audit_log table mid-session -> verify_audit_chain MUST classify SQLITE_ERROR as
        // AuditIntegrity and latch integrity_failed so trading halts immediately!
        ledger
            .connection()
            .execute("DROP TABLE audit_log", [])
            .unwrap();
        assert!(matches!(
            ledger.verify_audit_chain(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("puneet-main").unwrap());
    }

    #[test]
    fn round2_4_edited_anchor_file_signature_invalid() {
        let dir = std::env::temp_dir().join(format!("om_anchor_sig_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();

        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        ledger
            .set_account_halted("puneet-main", true, Some("drill"), now)
            .unwrap();

        let first_hash: String = ledger
            .connection()
            .query_row("SELECT entry_hash FROM audit_log WHERE seq = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let forged = serde_json::json!({
            "seq": 1,
            "entry_hash": first_hash,
            "updated_utc": now.to_rfc3339(),
            "signature": "0000deadbeef"
        });
        std::fs::write(&anchor_path, forged.to_string()).unwrap();
        let err = ledger.verify_audit_chain().unwrap_err();
        assert!(err.to_string().contains("signature invalid"), "got: {err}");
        assert!(matches!(
            ledger.sync_anchor(),
            Err(StorageError::AuditIntegrity(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round2_6_anchor_write_failure_reports_committed_anchor_pending_and_recovers() {
        let fail = Arc::new(AtomicBool::new(true));
        let anchor = Box::new(FlakyAnchor {
            fail: Arc::clone(&fail),
            fail_load_io: Arc::new(AtomicBool::new(false)),
            inner: InMemoryAuditAnchor::default(),
        });
        let mut ledger = Ledger::open_in_memory(test_key(), Some(anchor)).unwrap();
        let now = Utc::now();

        let out = ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(matches!(out, WriteOutcome::CommittedAnchorPending { .. }));
        let out2 = ledger
            .set_account_halted("puneet-main", true, Some("halt"), now)
            .unwrap();
        assert!(matches!(out2, WriteOutcome::CommittedAnchorPending { .. }));
        assert!(ledger.is_account_halted("puneet-main").unwrap());

        fail.store(false, Ordering::SeqCst);
        ledger.sync_anchor().unwrap();
        assert!(ledger.verify_audit_chain().is_ok());
    }

    #[test]
    fn on_disk_reopen_preserves_halt_version_submitted_utc_and_anchor() {
        let dir = std::env::temp_dir().join(format!("om_reopen_test_{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ledger.db");
        let anchor_path = dir.join("audit.anchor");
        let now = Utc::now();
        let tag_str: String;

        {
            let mut ledger = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            ledger.upsert_account(&sample_account(false)).unwrap();
            let mut order = Order::new_draft(
                "puneet-main",
                TradingMode::Paper,
                OrderSource::Cli,
                OrderRole::Entry,
                Exchange::NSE,
                "INFY",
                408065,
                Side::Buy,
                Product::CNC,
                OrderType::Limit,
                Validity::Day,
                10,
                Some(Price::from_str_exact("1500.00").unwrap()),
                None,
                None,
                Some("req-disk-1".into()),
                None,
                now,
            )
            .unwrap();
            tag_str = order.client_tag.as_str().to_string();
            ledger
                .save_order_transition(&mut order, None, "Draft", "{}", now)
                .unwrap();
            order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
            ledger
                .save_order_transition(
                    &mut order,
                    Some(OrderState::RiskCheck),
                    "Submitting",
                    "{}",
                    now,
                )
                .unwrap();
            ledger
                .set_account_halted("puneet-main", true, Some("persisted halt"), now)
                .unwrap();
        }

        {
            let mut reopened = Ledger::open(
                &db_path,
                test_key(),
                Box::new(FileAuditAnchor::new(&anchor_path)),
            )
            .unwrap();
            assert!(reopened.is_account_halted("puneet-main").unwrap());
            let (promoted, outcome) = reopened.promote_submitting_to_unknown_on_boot(now).unwrap();
            assert_eq!(promoted, 1);
            assert_eq!(outcome, WriteOutcome::Committed);
            let o = reopened.find_by_client_tag(&tag_str).unwrap().unwrap();
            assert_eq!(o.state, OrderState::Unknown { escalated: false });
            assert_eq!(o.version, 3);
            assert!(o.submitted_utc.is_some());
            assert!(reopened.verify_audit_chain().is_ok());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
