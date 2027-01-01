//! Atomic fill recording, duplicate/conflict detection, and shortfall queries (`INT-5`).

use super::orders::{
    build_order_audit_payload, persist_order_in_tx, row_to_order, SELECT_ORDER_COLS,
};
use super::{
    FillCompleteness, FillRecord, FillWriteOutcome, Ledger, OrderFillShortfall, StorageError,
};
use crate::audit;
use chrono::{DateTime, Utc};
use om_domain::{Order, OrderState, Price};
use rusqlite::params;

impl Ledger {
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

    /// Signed net filled quantity per instrument and product, from fills at or after `since_utc`.
    ///
    /// The caller chooses `since_utc` to match the period its broker snapshot covers. Summing the
    /// whole ledger instead would count positions opened on earlier days a second time.
    pub fn net_filled_quantities_since(
        &self,
        account_id: &str,
        mode: om_domain::TradingMode,
        since_utc: DateTime<Utc>,
    ) -> Result<
        std::collections::HashMap<(om_domain::Exchange, String, om_domain::Product), i64>,
        StorageError,
    > {
        use om_domain::{Exchange, Product};
        use std::collections::HashMap;
        let mut stmt = self.conn.prepare(
            "SELECT o.exchange, o.tradingsymbol, o.product, o.side, COALESCE(SUM(f.qty), 0)
             FROM fills f
             INNER JOIN orders o ON o.internal_id = f.internal_id
             WHERE o.account_id = ?1 AND o.mode = ?2 AND f.filled_utc >= ?3
             GROUP BY o.exchange, o.tradingsymbol, o.product, o.side",
        )?;
        let since = since_utc.to_rfc3339();
        let rows = stmt.query_map(params![account_id, mode.as_db_str(), since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut map: HashMap<(Exchange, String, Product), i64> = HashMap::new();
        for row in rows {
            let (ex_s, sym, prod_s, side_s, qty) = row?;
            let exchange = match ex_s.as_str() {
                "NSE" => Exchange::NSE,
                "BSE" => Exchange::BSE,
                "NFO" => Exchange::NFO,
                "BFO" => Exchange::BFO,
                "CDS" => Exchange::CDS,
                "MCX" => Exchange::MCX,
                other => {
                    return Err(StorageError::Domain(format!(
                        "invalid exchange '{other}' in orders"
                    )));
                }
            };
            let product = match prod_s.as_str() {
                "CNC" => Product::CNC,
                "MIS" => Product::MIS,
                "NRML" => Product::NRML,
                other => {
                    return Err(StorageError::Domain(format!(
                        "invalid product '{other}' in orders"
                    )));
                }
            };
            let signed = match side_s.as_str() {
                "Buy" => qty,
                "Sell" => -qty,
                other => {
                    return Err(StorageError::Domain(format!(
                        "invalid side '{other}' in orders"
                    )));
                }
            };
            *map.entry((exchange, sym.to_ascii_uppercase(), product))
                .or_insert(0) += signed;
        }
        Ok(map)
    }
}
