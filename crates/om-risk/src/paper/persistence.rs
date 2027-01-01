//! Saving and restoring Paper Engine state (`ADR-22`).
//!
//! Every save is wrapped in an envelope naming its schema, account, mode, time and charge
//! schedule. Loading refuses a save made by another schema, account or mode instead of guessing.
//!
//! A failed save is never silent: it is kept in `durability_error`, emitted as
//! `PaperExecutionEvent::PersistenceFailed`, and blocks new orders until a save succeeds.

use super::lifecycle::expire_due_orders;
use super::state::{PaperOrder, PaperPosition, PaperState, PositionKey};
use super::{PaperExecutionEvent, PaperFillEvent};
use chrono::{DateTime, Utc};
use om_broker::{BrokerError, BrokerTradeSnapshot, HoldingSnapshot};
use om_domain::{Money, TradingMode};
use om_storage::StorageError;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Raise this whenever the meaning or shape of [`PaperStateSnapshot`] changes.
pub(super) const PAPER_SNAPSHOT_SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Envelope<S> {
    schema_version: u32,
    account_id: String,
    mode: TradingMode,
    saved_utc: DateTime<Utc>,
    /// Kept for audit. A newer schedule applies to new fills only, so it does not block loading.
    charge_schedule_version: String,
    state: S,
}

/// Where automatic saves go, and the error from the latest one.
pub(super) struct SaveTarget {
    path: PathBuf,
    last_error: Option<String>,
}

/// Serializable durable snapshot of Paper Engine state persisted in SQLite or auto-save file (#17).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaperStateSnapshot {
    now_utc: DateTime<Utc>,
    next_order_seq: u64,
    next_trade_seq: u64,
    orders: Vec<PaperOrder>,
    trades: Vec<BrokerTradeSnapshot>,
    fill_events: Vec<PaperFillEvent>,
    positions: Vec<PaperPosition>,
    holdings: Vec<HoldingSnapshot>,
    total_charges: Money,
    equity_cash: Money,
    commodity_cash: Option<Money>,
}

impl PaperState {
    pub(super) fn to_snapshot(&self) -> PaperStateSnapshot {
        PaperStateSnapshot {
            now_utc: self.now_utc,
            next_order_seq: self.next_order_seq,
            next_trade_seq: self.next_trade_seq,
            orders: self.orders.clone(),
            trades: self.trades.clone(),
            fill_events: self.fill_events.clone(),
            positions: self.positions.values().cloned().collect(),
            holdings: self.holdings.clone(),
            total_charges: self.total_charges,
            equity_cash: self.equity_cash,
            commodity_cash: self.commodity_cash,
        }
    }

    /// The current state as envelope JSON.
    pub(super) fn to_saved_json(&self, saved_utc: DateTime<Utc>) -> Result<String, StorageError> {
        Ok(serde_json::to_string(&Envelope {
            schema_version: PAPER_SNAPSHOT_SCHEMA,
            account_id: self.config.account_id.clone(),
            mode: TradingMode::Paper,
            saved_utc,
            charge_schedule_version: self.config.charges.version.clone(),
            state: self.to_snapshot(),
        })?)
    }

    /// Replaces this state with a saved one after checking that it belongs here, then expires
    /// orders whose time passed while the engine was stopped.
    pub(super) fn restore_saved_json(
        &mut self,
        raw: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        // The header is checked before the state is parsed, so an incompatible save is reported
        // as such rather than as a missing field.
        let header: Envelope<serde::de::IgnoredAny> = serde_json::from_str(raw)
            .map_err(|e| StorageError::Domain(format!("paper save has no valid header: {e}")))?;
        let refuse = |what: &str, found: String, expected: String| {
            Err(StorageError::Domain(format!(
                "paper save refused: {what} is {found}, expected {expected}"
            )))
        };
        if header.schema_version != PAPER_SNAPSHOT_SCHEMA {
            return refuse(
                "schema version",
                header.schema_version.to_string(),
                PAPER_SNAPSHOT_SCHEMA.to_string(),
            );
        }
        if header.mode != TradingMode::Paper {
            return refuse("mode", format!("{:?}", header.mode), "Paper".into());
        }
        if header.account_id != self.config.account_id {
            return refuse("account", header.account_id, self.config.account_id.clone());
        }
        let saved: Envelope<PaperStateSnapshot> = serde_json::from_str(raw)?;
        self.apply_snapshot(saved.state);
        self.now_utc = self.now_utc.max(now_utc);
        let now_utc = self.now_utc;
        expire_due_orders(self, now_utc);
        Ok(())
    }

    /// Turns on automatic saves and makes the first one, so a bad path fails at startup.
    pub(super) fn enable_auto_save(&mut self, path: &Path) -> Result<(), StorageError> {
        if path.exists() {
            let raw = std::fs::read_to_string(path).map_err(io_error)?;
            let now_utc = self.now_utc;
            self.restore_saved_json(&raw, now_utc)?;
        }
        write_atomically(path, &self.to_saved_json(self.now_utc)?)?;
        self.save_target = Some(SaveTarget {
            path: path.to_path_buf(),
            last_error: None,
        });
        Ok(())
    }

    /// Saves after a change. Failure is recorded and announced once per outage.
    pub(super) fn auto_save(&mut self) {
        let Some(target) = &self.save_target else {
            return;
        };
        let error = self
            .to_saved_json(self.now_utc)
            .and_then(|json| write_atomically(&target.path, &json))
            .err()
            .map(|e| e.to_string());
        let was_healthy = target.last_error.is_none();
        if let (true, Some(detail)) = (was_healthy, &error) {
            self.event_queue
                .push_back(PaperExecutionEvent::PersistenceFailed {
                    detail: detail.clone(),
                    at_utc: self.now_utc,
                });
        }
        if let Some(target) = &mut self.save_target {
            target.last_error = error;
        }
    }

    pub(super) fn durability_error(&self) -> Option<String> {
        self.save_target.as_ref()?.last_error.clone()
    }

    /// Refuses new work while state cannot be saved, after retrying the save once.
    pub(super) fn require_durable(&mut self) -> Result<(), BrokerError> {
        if self.durability_error().is_some() {
            self.auto_save();
        }
        match self.durability_error() {
            None => Ok(()),
            Some(detail) => Err(BrokerError::Rejected {
                plain_reason: "Paper Engine cannot save its state; new orders are paused".into(),
                raw_reason: detail,
            }),
        }
    }

    fn apply_snapshot(&mut self, snap: PaperStateSnapshot) {
        self.now_utc = snap.now_utc;
        self.next_order_seq = snap.next_order_seq;
        self.next_trade_seq = snap.next_trade_seq;
        self.orders = snap.orders;
        self.trades = snap.trades;
        self.fill_events = snap.fill_events;
        self.positions.clear();
        for p in snap.positions {
            let key = PositionKey {
                exchange: p.exchange,
                tradingsymbol: p.tradingsymbol.clone(),
                product: p.product,
            };
            self.positions.insert(key, p);
        }
        self.holdings = snap.holdings;
        self.total_charges = snap.total_charges;
        self.equity_cash = snap.equity_cash;
        self.commodity_cash = snap.commodity_cash;
        self.rebuild_indexes();
    }
}

/// Writes a temporary file, syncs it, renames it over `path`, then syncs the directory so the
/// rename itself survives a power loss.
fn write_atomically(path: &Path, json: &str) -> Result<(), StorageError> {
    let tmp = path.with_extension("json.tmp");
    let mut file = File::create(&tmp).map_err(io_error)?;
    file.write_all(json.as_bytes()).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    std::fs::rename(&tmp, path).map_err(io_error)?;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    File::open(dir).and_then(|d| d.sync_all()).map_err(io_error)
}

fn io_error(e: std::io::Error) -> StorageError {
    StorageError::Domain(format!("paper save: {e}"))
}
