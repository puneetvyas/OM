//! Order lifecycle persistence, chronological admission, and batched transitions.

use super::{Ledger, RiskDecisionRecord, StorageError, WriteOutcome};
use crate::audit;
use chrono::{DateTime, Utc};
use om_domain::{
    ClientTag, Exchange, InFlightOps, MarketProtection, Order, OrderRole, OrderSource, OrderState,
    OrderType, Price, Product, Side, TradingMode, Validity,
};
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

/// What `RSK-7` compares to find a repeated order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentSubmission {
    pub internal_id: Uuid,
    pub request_id: Option<String>,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub quantity: u64,
    pub submitted_utc: DateTime<Utc>,
}

/// Two selects, because one with `OR` cannot use the index on `submitted_utc`. `updated_utc` of a
/// `RiskCheck` row is the moment it was approved.
pub(super) const SUBMISSIONS_SINCE: &str =
    "SELECT internal_id, request_id, exchange, tradingsymbol, side, quantity, submitted_utc
     FROM orders
     WHERE account_id = ?1 AND mode = ?2 AND submitted_utc >= ?3
       AND state NOT IN ('Draft', 'Blocked')
     UNION ALL
     SELECT internal_id, request_id, exchange, tradingsymbol, side, quantity, updated_utc
     FROM orders INDEXED BY idx_orders_state
     WHERE account_id = ?1 AND mode = ?2 AND state = 'RiskCheck' AND updated_utc >= ?3";

pub(super) const COUNT_ORDERS_SINCE: &str = "SELECT COUNT(*) FROM orders
     WHERE account_id = ?1 AND mode = ?2 AND created_utc >= ?3
       AND state != 'Draft' AND state != 'Blocked'";

fn parse_exchange(code: &str) -> Result<Exchange, StorageError> {
    Exchange::from_code(code)
        .ok_or_else(|| StorageError::Domain(format!("invalid exchange: {code}")))
}

fn parse_side(text: &str) -> Result<Side, StorageError> {
    match text {
        "Buy" => Ok(Side::Buy),
        "Sell" => Ok(Side::Sell),
        other => Err(StorageError::Domain(format!("invalid side: {other}"))),
    }
}

const ACTIVE_STATES: &str =
    "'RiskCheck', 'Submitting', 'Unknown', 'UnknownEscalated', 'Acknowledged', 'PartiallyFilled'";

impl Ledger {
    pub fn order_exists(&self, internal_id: Uuid) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orders WHERE internal_id = ?1)",
            [internal_id.to_string()],
            |r| r.get(0),
        )?)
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
               AND (state = 'Draft' OR state IN ({ACTIVE_STATES}))
             ORDER BY created_utc ASC, rowid ASC"
        ))?;
        let rows = stmt.query_map(params![account_id, mode.as_db_str()], row_to_order)?;
        rows.map(|row| row?).collect()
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

    /// Lookup by broker-assigned `broker_order_id` scoped to `(account_id, mode)` (Phase 1D reconciliation).
    pub fn find_by_broker_order_id(
        &self,
        account_id: &str,
        mode: TradingMode,
        broker_order_id: &str,
    ) -> Result<Option<Order>, StorageError> {
        self.conn
            .query_row(
                &format!(
                    "{SELECT_ORDER_COLS} FROM orders
                     WHERE account_id = ?1 AND mode = ?2 AND broker_order_id = ?3
                     ORDER BY created_utc DESC, rowid DESC LIMIT 1"
                ),
                params![account_id, mode.as_db_str(), broker_order_id],
                row_to_order,
            )
            .optional()?
            .transpose()
    }

    /// Lists orders for one `(account_id, mode)` newest first (bounded by `limit`, Phase 1D CLI).
    pub fn list_orders_for_account(
        &self,
        account_id: &str,
        mode: TradingMode,
        limit: usize,
    ) -> Result<Vec<Order>, StorageError> {
        let cap = limit.clamp(1, 5_000) as i64;
        let mut stmt = self.conn.prepare(&format!(
            "{SELECT_ORDER_COLS} FROM orders
             WHERE account_id = ?1 AND mode = ?2
             ORDER BY created_utc DESC, rowid DESC
             LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![account_id, mode.as_db_str(), cap], row_to_order)?;
        rows.map(|row| row?).collect()
    }

    /// Orders sent, or approved and about to be sent, at or after `since_utc` (`RSK-7`).
    ///
    /// The time is when the order left, not when its draft was written: a draft may wait for hours.
    /// Drafts, blocked orders and orders withdrawn before they were sent are left out.
    pub fn submissions_since(
        &self,
        account_id: &str,
        mode: TradingMode,
        since_utc: DateTime<Utc>,
    ) -> Result<Vec<RecentSubmission>, StorageError> {
        let mut stmt = self.conn.prepare_cached(SUBMISSIONS_SINCE)?;
        let mut rows = stmt.query(params![
            account_id,
            mode.as_db_str(),
            since_utc.to_rfc3339()
        ])?;
        let mut found = Vec::new();
        while let Some(r) = rows.next()? {
            let (id, exchange, side, sent): (String, String, String, String) =
                (r.get(0)?, r.get(2)?, r.get(4)?, r.get(6)?);
            found.push(RecentSubmission {
                internal_id: Uuid::parse_str(&id)
                    .map_err(|e| StorageError::Domain(e.to_string()))?,
                request_id: r.get(1)?,
                exchange: parse_exchange(&exchange)?,
                tradingsymbol: r.get(3)?,
                side: parse_side(&side)?,
                quantity: r.get::<_, i64>(5)? as u64,
                submitted_utc: DateTime::parse_from_rfc3339(&sent)
                    .map_err(|e| StorageError::Domain(e.to_string()))?
                    .with_timezone(&Utc),
            });
        }
        Ok(found)
    }

    /// Include every active submission, plus recent history for terminal corrections.
    /// Select row IDs first so overlapping rows are decoded once. Drafts have never been sent.
    pub fn orders_for_reconciliation(
        &self,
        account_id: &str,
        mode: TradingMode,
        recent_limit: u32,
    ) -> Result<Vec<Order>, StorageError> {
        let mut stmt = self.conn.prepare(&format!(
            "WITH recent AS (
                SELECT rowid FROM orders WHERE account_id = ?1 AND mode = ?2
                ORDER BY created_utc DESC, rowid DESC LIMIT ?3
             )
             {SELECT_ORDER_COLS} FROM orders WHERE rowid IN (
                SELECT rowid FROM recent
                UNION
                SELECT rowid FROM orders WHERE account_id = ?1 AND mode = ?2
                  AND state IN ({ACTIVE_STATES})
             ) AND state != 'Draft'
             ORDER BY created_utc DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map(
            params![account_id, mode.as_db_str(), recent_limit],
            row_to_order,
        )?;
        rows.map(|row| row?).collect()
    }

    /// Total persisted orders for `(account_id, mode)` (used for `ADR-13` empty-DB cold-boot detection).
    pub fn count_orders_for_account(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<usize, StorageError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM orders WHERE account_id = ?1 AND mode = ?2",
            params![account_id, mode.as_db_str()],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Count of non-blocked orders created at or after `since_utc` for `RSK-9` daily order count.
    pub fn count_orders_since(
        &self,
        account_id: &str,
        mode: TradingMode,
        since_utc: DateTime<Utc>,
    ) -> Result<u32, StorageError> {
        let count: i64 = self.conn.query_row(
            COUNT_ORDERS_SINCE,
            params![account_id, mode.as_db_str(), since_utc.to_rfc3339()],
            |r| r.get(0),
        )?;
        Ok(count.clamp(0, i64::from(u32::MAX)) as u32)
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
}

pub(super) const SELECT_ORDER_COLS: &str =
    "SELECT internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
    account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
    side, product, order_type, validity_json, quantity, filled_quantity,
    price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
    cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
    version, submitted_utc, created_utc, updated_utc";

pub(super) fn build_order_audit_payload(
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

pub(super) fn persist_order_in_tx(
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

pub(super) fn row_to_order(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Order, StorageError>> {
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
        let exchange = parse_exchange(&exchange_s)?;
        let side = parse_side(&side_s)?;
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
