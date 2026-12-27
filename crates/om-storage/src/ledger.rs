use crate::audit;
use crate::migrations;
use chrono::{DateTime, Utc};
use om_domain::{
    ClientTag, Exchange, MarketProtection, Money, Order, OrderRole, OrderSource, OrderState,
    OrderType, PendingOp, Price, Product, Side, TradingMode, Validity,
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

/// Transactional SQLite Ledger & Audit Store (INT-1..2, INT-5, STP-5, SEC-7).
pub struct Ledger {
    conn: Connection,
}

impl Ledger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let conn = Connection::open(path)?;
        migrations::run_migrations(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        migrations::run_migrations(&conn)?;
        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// True if no accounts or orders exist yet — signals empty-DB cold boot -> HALTED (ADR-13).
    pub fn is_empty_cold_db(&self) -> Result<bool, StorageError> {
        let order_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))?;
        let audit_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))?;
        Ok(order_count == 0 && audit_count == 0)
    }

    pub fn upsert_account(&mut self, acc: &AccountRecord) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO accounts (account_id, label, color_hex, mode_default, bod_capital_dec, is_halted, halt_reason, updated_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(account_id) DO UPDATE SET
               label = excluded.label,
               color_hex = excluded.color_hex,
               mode_default = excluded.mode_default,
               bod_capital_dec = excluded.bod_capital_dec,
               is_halted = excluded.is_halted,
               halt_reason = excluded.halt_reason,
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
        let payload = serde_json::to_string(acc)?;
        audit::append_entry(&tx, "ACCOUNT_UPSERT", &payload, acc.updated_utc)?;
        tx.commit()?;
        Ok(())
    }

    /// Persists Halt state across restarts (STP-5).
    pub fn set_account_halted(
        &mut self,
        account_id: &str,
        halted: bool,
        reason: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE accounts SET is_halted = ?1, halt_reason = ?2, updated_utc = ?3 WHERE account_id = ?4",
            params![i32::from(halted), reason, now_utc.to_rfc3339(), account_id],
        )?;
        let payload = serde_json::json!({
            "account_id": account_id,
            "is_halted": halted,
            "reason": reason,
        })
        .to_string();
        audit::append_entry(
            &tx,
            if halted { "RISK_HALT" } else { "RISK_RESUME" },
            &payload,
            now_utc,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn is_account_halted(&self, account_id: &str) -> Result<bool, StorageError> {
        let flag: i32 = self.conn.query_row(
            "SELECT is_halted FROM accounts WHERE account_id = ?1",
            [account_id],
            |r| r.get(0),
        )?;
        Ok(flag != 0)
    }

    /// Atomically writes/updates an order, appends `order_events`, and seals a SHA-256 `audit_log` row (INT-1, SEC-7).
    pub fn save_order_transition(
        &mut self,
        order: &Order,
        from_state: Option<OrderState>,
        event_label: &str,
        detail_json: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        let source_json = serde_json::to_string(&order.source)?;
        let validity_json = serde_json::to_string(&order.validity)?;
        let pending_op_json = serde_json::to_string(&order.pending_op)?;
        let mkt_prot_json = order
            .market_protection
            .map(|m| serde_json::to_string(&m))
            .transpose()?;

        tx.execute(
            "INSERT INTO orders (
                internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
                account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
                side, product, order_type, validity_json, quantity, filled_quantity,
                price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
                cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
                created_utc, updated_utc
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22, ?23,
                ?24, ?25, ?26, ?27, ?28,
                ?29, ?30
            )
            ON CONFLICT(internal_id) DO UPDATE SET
                broker_order_id   = excluded.broker_order_id,
                quantity          = excluded.quantity,
                filled_quantity   = excluded.filled_quantity,
                price_dec         = excluded.price_dec,
                trigger_price_dec = excluded.trigger_price_dec,
                state             = excluded.state,
                pending_op_json   = excluded.pending_op_json,
                cancel_requested  = excluded.cancel_requested,
                mod_count         = excluded.mod_count,
                broker_sub_status = excluded.broker_sub_status,
                reject_plain      = excluded.reject_plain,
                reject_raw        = excluded.reject_raw,
                updated_utc       = excluded.updated_utc",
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
                pending_op_json,
                i32::from(order.cancel_requested),
                i32::from(order.mod_count),
                order.broker_sub_status,
                order.reject_reason_plain,
                order.reject_reason_raw,
                order.created_utc.to_rfc3339(),
                order.updated_utc.to_rfc3339(),
            ],
        )?;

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

        let audit_payload = serde_json::json!({
            "internal_id": order.internal_id.to_string(),
            "client_tag": order.client_tag.as_str(),
            "broker_order_id": order.broker_order_id,
            "from_state": from_state.map(|s| s.as_db_str()),
            "to_state": order.state.as_db_str(),
            "event": event_label,
            "cancel_requested": order.cancel_requested,
        })
        .to_string();
        audit::append_entry(&tx, "ORDER_TRANSITION", &audit_payload, now_utc)?;
        tx.commit()?;
        Ok(())
    }

    /// Strict idempotency lookup by `(account_id, request_id)` (CLI-6, ACT-2).
    pub fn find_by_request_id(
        &self,
        account_id: &str,
        request_id: &str,
    ) -> Result<Option<Order>, StorageError> {
        self.conn
            .query_row(
                "SELECT internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
                        account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
                        side, product, order_type, validity_json, quantity, filled_quantity,
                        price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
                        cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
                        created_utc, updated_utc
                 FROM orders WHERE account_id = ?1 AND request_id = ?2",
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
                "SELECT internal_id, parent_internal_id, request_id, client_tag, broker_order_id,
                        account_id, mode, source_json, role, exchange, tradingsymbol, instrument_token,
                        side, product, order_type, validity_json, quantity, filled_quantity,
                        price_dec, trigger_price_dec, mkt_prot_json, state, pending_op_json,
                        cancel_requested, mod_count, broker_sub_status, reject_plain, reject_raw,
                        created_utc, updated_utc
                 FROM orders WHERE client_tag = ?1",
                [tag],
                row_to_order,
            )
            .optional()?
            .transpose()
    }

    /// Crash-boot safety step 1 (ADR-09): promotes every persisted `Submitting` row to `Unknown`
    /// so no in-flight order is ever blindly re-submitted after a crash.
    pub fn promote_submitting_to_unknown_on_boot(
        &mut self,
        now_utc: DateTime<Utc>,
    ) -> Result<usize, StorageError> {
        let tx = self.conn.transaction()?;
        let mut ids: Vec<String> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT internal_id FROM orders WHERE state = 'Submitting'")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                ids.push(r?);
            }
        }
        for id in &ids {
            tx.execute(
                "UPDATE orders SET state = 'Unknown', updated_utc = ?1 WHERE internal_id = ?2",
                params![now_utc.to_rfc3339(), id],
            )?;
            tx.execute(
                "INSERT INTO order_events (internal_id, from_state, to_state, event_label, detail_json, created_utc)
                 VALUES (?1, 'Submitting', 'Unknown', 'CrashBootPromote', '{}', ?2)",
                params![id, now_utc.to_rfc3339()],
            )?;
            let payload = serde_json::json!({"internal_id": id, "reason": "crash_boot_promote"}).to_string();
            audit::append_entry(&tx, "BOOT_PROMOTE_UNKNOWN", &payload, now_utc)?;
        }
        tx.commit()?;
        Ok(ids.len())
    }

    /// Inserts a trade fill deduplicated by `(broker_order_id, broker_trade_id)` (INT-5).
    /// Returns `true` if newly inserted, `false` if duplicate safely ignored.
    pub fn record_fill_dedup(&mut self, fill: &FillRecord) -> Result<bool, StorageError> {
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
        if changed > 0 {
            let payload = serde_json::to_string(fill)?;
            audit::append_entry(&tx, "FILL_RECORDED", &payload, fill.filled_utc)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn record_risk_decision(&mut self, dec: &RiskDecisionRecord) -> Result<(), StorageError> {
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
        audit::append_entry(&tx, "RISK_DECISION", &payload, dec.decided_utc)?;
        tx.commit()?;
        Ok(())
    }

    pub fn verify_audit_chain(
        &self,
    ) -> Result<audit::AuditVerification, Box<dyn std::error::Error>> {
        audit::verify_chain(&self.conn)
    }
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
    let pending_op_json: String = r.get(22)?;
    let cancel_requested: i32 = r.get(23)?;
    let mod_count: i32 = r.get(24)?;
    let broker_sub_status: Option<String> = r.get(25)?;
    let reject_plain: Option<String> = r.get(26)?;
    let reject_raw: Option<String> = r.get(27)?;
    let created_s: String = r.get(28)?;
    let updated_s: String = r.get(29)?;

    let parsed = (|| -> Result<Order, StorageError> {
        let internal_id = Uuid::parse_str(&internal_id_s)
            .map_err(|e| StorageError::Domain(e.to_string()))?;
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
        let pending_op: PendingOp = serde_json::from_str(&pending_op_json)?;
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
            pending_op,
            cancel_requested: cancel_requested != 0,
            mod_count: mod_count as u8,
            broker_sub_status,
            reject_reason_plain: reject_plain,
            reject_reason_raw: reject_raw,
            created_utc,
            updated_utc,
        })
    })();

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::OrderEvent;

    fn seed_account(ledger: &mut Ledger) {
        ledger
            .upsert_account(&AccountRecord {
                account_id: "puneet-main".into(),
                label: "Puneet Primary".into(),
                color_hex: "#38bdf8".into(),
                mode_default: TradingMode::Paper,
                bod_capital: Money::from_str_exact("500000.00").unwrap(),
                is_halted: false,
                halt_reason: None,
                updated_utc: Utc::now(),
            })
            .unwrap();
    }

    #[test]
    fn write_before_send_idempotency_crash_promotion_and_dedup_fills() {
        let mut ledger = Ledger::open_in_memory().unwrap();
        assert!(ledger.is_empty_cold_db().unwrap());
        seed_account(&mut ledger);
        assert!(!ledger.is_empty_cold_db().unwrap());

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
            10,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            Some("cli-req-42".into()),
            None,
            now,
        )
        .unwrap();

        ledger
            .save_order_transition(&order, None, "DraftCreated", "{}", now)
            .unwrap();

        // Idempotent lookup by (account_id, request_id) works (ACT-2)
        let found = ledger
            .find_by_request_id("puneet-main", "cli-req-42")
            .unwrap()
            .unwrap();
        assert_eq!(found.internal_id, order.internal_id);

        // Advance to Submitting and simulate crash before HTTP ACK returns
        order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        ledger
            .save_order_transition(&order, Some(OrderState::RiskCheck), "Submitting", "{}", now)
            .unwrap();

        // Boot recovery must promote Submitting -> Unknown automatically (ADR-09)
        let promoted = ledger.promote_submitting_to_unknown_on_boot(now).unwrap();
        assert_eq!(promoted, 1);
        let reloaded = ledger
            .find_by_client_tag(order.client_tag.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.state, OrderState::Unknown { escalated: false });

        // Duplicate fill by same (broker_order_id, broker_trade_id) is ignored (INT-5)
        let fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: "B-100".into(),
            broker_trade_id: "T-900".into(),
            qty: 10,
            price: Price::from_str_exact("1499.50").unwrap(),
            est_charges: Money::from_str_exact("18.25").unwrap(),
            actual_charges: None,
            filled_utc: now,
        };
        assert!(ledger.record_fill_dedup(&fill).unwrap());
        assert!(!ledger.record_fill_dedup(&fill).unwrap());

        // Audit chain verifies cleanly
        let ver = ledger.verify_audit_chain().unwrap();
        assert!(ver.entries_checked >= 5);
    }

    #[test]
    fn audit_chain_detects_tampering_and_halt_persists() {
        let mut ledger = Ledger::open_in_memory().unwrap();
        seed_account(&mut ledger);
        let now = Utc::now();
        ledger
            .set_account_halted("puneet-main", true, Some("daily loss breach"), now)
            .unwrap();
        assert!(ledger.is_account_halted("puneet-main").unwrap());
        assert!(ledger.verify_audit_chain().is_ok());

        // Tamper with audit payload directly in SQLite -> verify_audit_chain MUST catch it (SEC-7)
        ledger
            .connection()
            .execute(
                "UPDATE audit_log SET payload_json = '{\"tampered\":true}' WHERE seq = 2",
                [],
            )
            .unwrap();
        assert!(ledger.verify_audit_chain().is_err());
    }
}
