use crate::audit::{self, AuditAnchor, AuditAnchorStore};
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
    #[error("sum of fills ({fills_sum}) disagrees with order.filled_quantity ({order_filled})")]
    FillQuantityMismatch { fills_sum: u64, order_filled: u64 },
    #[error("audit anchor persistence failed: {0}")]
    Anchor(String),
}

/// Outcome of a committed ledger write (Should Fix #6).
///
/// Separates a successful SQLite commit from an external anchor I/O error so callers NEVER
/// mistake a committed DB write for a failed transaction or retry a duplicate insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    Committed,
    CommittedAnchorPending { anchor_error: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillWriteOutcome {
    Applied(WriteOutcome),
    DuplicateIgnored,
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
pub struct Ledger {
    conn: Connection,
    audit_hmac_key: SecretString,
    audit_anchor: Option<Box<dyn AuditAnchorStore>>,
}

impl Ledger {
    /// Production constructor: requires BOTH an HMAC key (from OS Keychain) and an external anchor store
    /// so an unkeyed or unanchored write can never corrupt a production audit chain (Should Fix #5).
    pub fn open(
        path: impl AsRef<Path>,
        audit_hmac_key: SecretString,
        audit_anchor: Box<dyn AuditAnchorStore>,
    ) -> Result<Self, StorageError> {
        let conn = Connection::open(path)?;
        migrations::run_migrations(&conn)?;
        Ok(Self {
            conn,
            audit_hmac_key,
            audit_anchor: Some(audit_anchor),
        })
    }

    /// In-memory constructor for tests and ephemeral paper simulations (still HMAC-keyed).
    pub fn open_in_memory(
        audit_hmac_key: SecretString,
        audit_anchor: Option<Box<dyn AuditAnchorStore>>,
    ) -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        migrations::run_migrations(&conn)?;
        Ok(Self {
            conn,
            audit_hmac_key,
            audit_anchor,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    fn key_bytes(&self) -> &[u8] {
        self.audit_hmac_key.expose_secret().as_bytes()
    }

    fn persist_anchor_nonfatal(&self, entry: &audit::AuditEntry) -> WriteOutcome {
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
            Ok(()) => WriteOutcome::Committed,
            Err(anchor_error) => WriteOutcome::CommittedAnchorPending { anchor_error },
        }
    }

    /// Retries persisting the signed external anchor from the committed `audit_log` head (Should Fix #6).
    pub fn sync_anchor(&self) -> Result<(), StorageError> {
        let Some(store) = &self.audit_anchor else {
            return Ok(());
        };
        if let Some(head) = audit::latest_entry(&self.conn)? {
            let signed = AuditAnchor::sign(
                self.key_bytes(),
                head.seq,
                head.entry_hash,
                head.created_utc,
            );
            store.save_anchor(&signed).map_err(StorageError::Anchor)?;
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
        let key = self.audit_hmac_key.clone();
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
        let entry = audit::append_entry(
            &tx,
            key.expose_secret().as_bytes(),
            "ACCOUNT_UPSERT",
            &payload,
            acc.updated_utc,
        )?;
        tx.commit()?;
        Ok(self.persist_anchor_nonfatal(&entry))
    }

    /// Persists Halt / Resume state across restarts (STP-5, Blocker #8).
    pub fn set_account_halted(
        &mut self,
        account_id: &str,
        halted: bool,
        reason: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<WriteOutcome, StorageError> {
        let key = self.audit_hmac_key.clone();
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
        let entry = audit::append_entry(
            &tx,
            key.expose_secret().as_bytes(),
            if halted { "RISK_HALT" } else { "RISK_RESUME" },
            &payload,
            now_utc,
        )?;
        tx.commit()?;
        Ok(self.persist_anchor_nonfatal(&entry))
    }

    pub fn is_account_halted(&self, account_id: &str) -> Result<bool, StorageError> {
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
        let key = self.audit_hmac_key.clone();
        let tx = self.conn.transaction()?;
        let new_version =
            persist_order_in_tx(&tx, order, from_state, event_label, detail_json, now_utc)?;
        let audit_payload = build_order_audit_payload(order, from_state, event_label, new_version);
        let entry = audit::append_entry(
            &tx,
            key.expose_secret().as_bytes(),
            "ORDER_TRANSITION",
            &audit_payload,
            now_utc,
        )?;
        tx.commit()?;
        order.version = new_version;
        Ok(self.persist_anchor_nonfatal(&entry))
    }

    /// **Blocker #10 + Should Fix #7:** Atomically cross-checks fill vs. order (`internal_id`,
    /// `broker_order_id`, `qty > 0`), inserts the deduplicated fill, verifies `SUM(fills.qty) == order.filled_quantity`,
    /// updates `orders` with optimistic `version`, and seals `audit_log` inside ONE SQLite transaction.
    pub fn record_fill_and_order_transition(
        &mut self,
        order: &mut Order,
        from_state: OrderState,
        event_label: &str,
        detail_json: &str,
        fill: &FillRecord,
        now_utc: DateTime<Utc>,
    ) -> Result<FillWriteOutcome, StorageError> {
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
            tx.rollback()?;
            return Ok(FillWriteOutcome::DuplicateIgnored);
        }

        let fills_sum: i64 = tx.query_row(
            "SELECT COALESCE(SUM(qty), 0) FROM fills WHERE internal_id = ?1",
            [order.internal_id.to_string()],
            |r| r.get(0),
        )?;
        if fills_sum as u64 != order.filled_quantity {
            tx.rollback()?;
            return Err(StorageError::FillQuantityMismatch {
                fills_sum: fills_sum as u64,
                order_filled: order.filled_quantity,
            });
        }

        let new_version = persist_order_in_tx(
            &tx,
            order,
            Some(from_state),
            event_label,
            detail_json,
            now_utc,
        )?;
        let fill_payload = serde_json::to_string(fill)?;
        audit::append_entry(
            &tx,
            key_bytes,
            "FILL_RECORDED",
            &fill_payload,
            fill.filled_utc,
        )?;
        let audit_payload =
            build_order_audit_payload(order, Some(from_state), event_label, new_version);
        let entry =
            audit::append_entry(&tx, key_bytes, "ORDER_TRANSITION", &audit_payload, now_utc)?;
        tx.commit()?;
        order.version = new_version;
        Ok(FillWriteOutcome::Applied(
            self.persist_anchor_nonfatal(&entry),
        ))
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
        let key = self.audit_hmac_key.clone();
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
                serde_json::json!({"internal_id": id, "reason": "crash_boot_promote"}).to_string();
            last_entry = Some(audit::append_entry(
                &tx,
                key_bytes,
                "BOOT_PROMOTE_UNKNOWN",
                &payload,
                now_utc,
            )?);
        }
        tx.commit()?;
        let outcome = match last_entry {
            Some(entry) => self.persist_anchor_nonfatal(&entry),
            None => WriteOutcome::Committed,
        };
        Ok((ids.len(), outcome))
    }

    pub fn record_risk_decision(
        &mut self,
        dec: &RiskDecisionRecord,
    ) -> Result<WriteOutcome, StorageError> {
        let key = self.audit_hmac_key.clone();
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
        let entry = audit::append_entry(
            &tx,
            key.expose_secret().as_bytes(),
            "RISK_DECISION",
            &payload,
            dec.decided_utc,
        )?;
        tx.commit()?;
        Ok(self.persist_anchor_nonfatal(&entry))
    }

    /// Verifies the full HMAC-SHA256 audit chain AND signed external anchor (Should Fix #4).
    pub fn verify_audit_chain(
        &self,
    ) -> Result<audit::AuditVerification, Box<dyn std::error::Error>> {
        let anchor_required = self.audit_anchor.is_some();
        let anchor = match &self.audit_anchor {
            Some(store) => store
                .load_anchor()
                .map_err(|e| Box::new(StorageError::Anchor(e)) as Box<dyn std::error::Error>)?,
            None => None,
        };
        audit::verify_chain(
            &self.conn,
            self.key_bytes(),
            anchor_required,
            anchor.as_ref(),
        )
    }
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

fn persist_order_in_tx(
    tx: &rusqlite::Transaction<'_>,
    order: &Order,
    from_state: Option<OrderState>,
    event_label: &str,
    detail_json: &str,
    now_utc: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let source_json = serde_json::to_string(&order.source)?;
    let validity_json = serde_json::to_string(&order.validity)?;
    let in_flight_json = serde_json::to_string(&order.in_flight)?;
    let mkt_prot_json = order
        .market_protection
        .map(|m| serde_json::to_string(&m))
        .transpose()?;

    let new_version = if from_state.is_none() {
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
        order.version
    } else {
        let next_v = order.version + 1;
        let updated = tx.execute(
            "UPDATE orders SET
                broker_order_id   = ?1,
                quantity          = ?2,
                filled_quantity   = ?3,
                price_dec         = ?4,
                trigger_price_dec = ?5,
                state             = ?6,
                pending_op_json   = ?7,
                cancel_requested  = ?8,
                mod_count         = ?9,
                broker_sub_status = ?10,
                reject_plain      = ?11,
                reject_raw        = ?12,
                version           = ?13,
                submitted_utc     = COALESCE(submitted_utc, ?14),
                updated_utc       = ?15
             WHERE internal_id = ?16 AND version = ?17",
            params![
                order.broker_order_id,
                order.quantity as i64,
                order.filled_quantity as i64,
                order.price.map(|p| p.to_string()),
                order.trigger_price.map(|p| p.to_string()),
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
        next_v
    };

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

    struct FlakyAnchor {
        fail: Arc<AtomicBool>,
        inner: InMemoryAuditAnchor,
    }
    impl AuditAnchorStore for FlakyAnchor {
        fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("disk full".into());
            }
            self.inner.save_anchor(anchor)
        }
        fn load_anchor(&self) -> Result<Option<AuditAnchor>, String> {
            self.inner.load_anchor()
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
    fn blocker_10_and_round2_7_atomic_fill_cross_checks_and_stale_version() {
        let mut ledger =
            Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default())))
                .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let now = Utc::now();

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
            100,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            Some("cli-req-42".into()),
            None,
            now,
        )
        .unwrap();

        ledger
            .save_order_transition(&mut order, None, "DraftCreated", "{}", now)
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
                    broker_order_id: "B-100".into(),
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

        let mut stale_copy = order.clone();

        order
            .apply(
                OrderEvent::TradeFill {
                    broker_order_id: "B-100".into(),
                    cumulative_filled: 100,
                },
                now,
            )
            .unwrap();

        // Should Fix #7a: fill for WRONG order internal_id MUST fail!
        let wrong_order_fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: Uuid::now_v7(),
            broker_order_id: "B-100".into(),
            broker_trade_id: "T-BAD-1".into(),
            qty: 100,
            price: Price::from_str_exact("1499.50").unwrap(),
            est_charges: Money::from_str_exact("18.25").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut order,
                OrderState::Acknowledged,
                "Filled",
                "{}",
                &wrong_order_fill,
                now
            ),
            Err(StorageError::FillOrderMismatch(_))
        ));

        // Should Fix #7b: 5-share fill when order claims 100 filled MUST fail & roll back!
        let bad_qty_fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: "B-100".into(),
            broker_trade_id: "T-BAD-2".into(),
            qty: 5,
            price: Price::from_str_exact("1499.50").unwrap(),
            est_charges: Money::from_str_exact("1.00").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert!(matches!(
            ledger.record_fill_and_order_transition(
                &mut order,
                OrderState::Acknowledged,
                "Filled",
                "{}",
                &bad_qty_fill,
                now
            ),
            Err(StorageError::FillQuantityMismatch {
                fills_sum: 5,
                order_filled: 100
            })
        ));

        // Valid 100-share fill succeeds atomically!
        let good_fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: "B-100".into(),
            broker_trade_id: "T-900".into(),
            qty: 100,
            price: Price::from_str_exact("1499.50").unwrap(),
            est_charges: Money::from_str_exact("18.25").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut order,
                    OrderState::Acknowledged,
                    "Filled",
                    "{}",
                    &good_fill,
                    now
                )
                .unwrap(),
            FillWriteOutcome::Applied(WriteOutcome::Committed)
        );
        // Replay is DuplicateIgnored
        assert_eq!(
            ledger
                .record_fill_and_order_transition(
                    &mut order,
                    OrderState::Acknowledged,
                    "Filled",
                    "{}",
                    &good_fill,
                    now
                )
                .unwrap(),
            FillWriteOutcome::DuplicateIgnored
        );

        // Stale copy rejected by version guard
        assert!(matches!(
            ledger.save_order_transition(
                &mut stale_copy,
                Some(OrderState::Acknowledged),
                "StaleOverwrite",
                "{}",
                now
            ),
            Err(StorageError::StaleOrderVersion {
                expected_version: 3,
                ..
            })
        ));
    }

    #[test]
    fn round2_4_deleted_or_edited_anchor_file_detected() {
        let dir = std::env::temp_dir().join(format!("om_anchor_test_{}", Uuid::now_v7()));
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
        assert!(ledger.verify_audit_chain().is_ok());

        // Editing the anchor file to point to seq=1 without valid HMAC signature MUST fail!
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

        // Deleting the anchor file altogether MUST also fail (cannot hide truncation)!
        std::fs::remove_file(&anchor_path).unwrap();
        let err2 = ledger.verify_audit_chain().unwrap_err();
        assert!(err2.to_string().contains("anchor missing"), "got: {err2}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round2_6_anchor_write_failure_reports_committed_anchor_pending_and_recovers() {
        let fail = Arc::new(AtomicBool::new(true));
        let anchor = Box::new(FlakyAnchor {
            fail: Arc::clone(&fail),
            inner: InMemoryAuditAnchor::default(),
        });
        let mut ledger = Ledger::open_in_memory(test_key(), Some(anchor)).unwrap();
        let now = Utc::now();

        // DB commit succeeds even when anchor store fails -> CommittedAnchorPending, NOT Err!
        let out = ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(matches!(out, WriteOutcome::CommittedAnchorPending { .. }));
        assert!(!ledger.is_account_halted("puneet-main").unwrap());

        let out2 = ledger
            .set_account_halted("puneet-main", true, Some("halt"), now)
            .unwrap();
        assert!(matches!(out2, WriteOutcome::CommittedAnchorPending { .. }));
        assert!(ledger.is_account_halted("puneet-main").unwrap());

        // Once disk recovers, sync_anchor() persists the signed head and verify passes!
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
