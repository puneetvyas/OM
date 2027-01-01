//! Saving and restoring Paper Engine state (`ADR-22`).
//!
//! Every base snapshot and every append-only journal record carries its schema version, account,
//! mode, time and a `generation_id` binding the journal strictly to one base snapshot. Loading
//! refuses any save from another schema, account, mode or unrelated generation, and refuses an
//! orphan journal whose base snapshot is missing.
//!
//! Normal mutations append a small O(1) delta line to `<path>.journal.ndjson` (fsynced with
//! `sync_data()`) rather than rewriting the entire history JSON, keeping latency flat across
//! multi-day soaks with thousands of historical fills. Compaction publishes a new base generation
//! recording `previous_generation_id`, unlinks the old journal, and syncs the directory: if a
//! crash occurs between rename and unlink, the next load sees `journal.generation_id ==
//! base.previous_generation_id` and discards the already-compacted journal instead of replaying
//! it twice. A partial final line with no trailing newline is treated as an uncommitted crash tail
//! and dropped cleanly; any newline-terminated malformed or checksum-failing line fails closed.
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
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Raise this whenever the meaning or shape of [`PaperStateSnapshot`] changes.
pub(super) const PAPER_SNAPSHOT_SCHEMA: u32 = 1;
const PAPER_JOURNAL_SCHEMA: u32 = 1;
/// Compact the append-only delta journal into a fresh atomic base snapshot after this many deltas.
const JOURNAL_COMPACT_THRESHOLD: usize = 256;

#[derive(Serialize, Deserialize)]
struct Envelope<S> {
    schema_version: u32,
    account_id: String,
    mode: TradingMode,
    saved_utc: DateTime<Utc>,
    /// Kept for audit. A newer schedule applies to new fills only, so it does not block loading.
    charge_schedule_version: String,
    /// Identifies this base snapshot generation so journals bind strictly to one base.
    #[serde(default)]
    generation_id: Option<Uuid>,
    /// Generation replaced by this compaction so a stale pre-unlink journal is safely discarded.
    #[serde(default)]
    previous_generation_id: Option<Uuid>,
    state: S,
}

#[derive(Serialize, Deserialize)]
struct JournalDelta {
    now_utc: DateTime<Utc>,
    next_order_seq: u64,
    next_trade_seq: u64,
    /// `(index_in_orders, order)` for any newly added or still-tracked active order.
    upserted_orders: Vec<(usize, PaperOrder)>,
    new_trades: Vec<BrokerTradeSnapshot>,
    new_fill_events: Vec<PaperFillEvent>,
    upserted_positions: Vec<PaperPosition>,
    removed_positions: Vec<PositionKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    holdings: Option<Vec<HoldingSnapshot>>,
    total_charges: Money,
    equity_cash: Money,
    commodity_cash: Option<Money>,
}

#[derive(Serialize, Deserialize)]
struct JournalRecord {
    schema_version: u32,
    account_id: String,
    mode: TradingMode,
    generation_id: Uuid,
    seq: u64,
    payload_sha256: String,
    delta: JournalDelta,
}

/// Where automatic saves go, incremental journal tracking state, and the latest error.
pub(super) struct SaveTarget {
    path: PathBuf,
    journal_path: PathBuf,
    generation_id: Uuid,
    journal_seq: u64,
    journal_entries: usize,
    persisted_order_count: usize,
    tracked_active_orders: BTreeSet<usize>,
    persisted_trade_count: usize,
    persisted_fill_count: usize,
    persisted_position_digests: HashMap<PositionKey, [u8; 32]>,
    persisted_holdings_digest: [u8; 32],
    last_error: Option<String>,
}

impl SaveTarget {
    fn snapshot_tracking_from(
        state: &PaperState,
        path: PathBuf,
        generation_id: Uuid,
    ) -> Result<Self, StorageError> {
        let journal_path = journal_path_for(&path);
        let tracked_active_orders = state
            .orders
            .iter()
            .enumerate()
            .filter_map(|(i, o)| (!o.is_terminal()).then_some(i))
            .collect();
        let mut persisted_position_digests = HashMap::with_capacity(state.positions.len());
        for (k, p) in &state.positions {
            persisted_position_digests.insert(k.clone(), json_sha256(p)?);
        }
        let persisted_holdings_digest = json_sha256(&state.holdings)?;
        Ok(Self {
            path,
            journal_path,
            generation_id,
            journal_seq: 0,
            journal_entries: 0,
            persisted_order_count: state.orders.len(),
            tracked_active_orders,
            persisted_trade_count: state.trades.len(),
            persisted_fill_count: state.fill_events.len(),
            persisted_position_digests,
            persisted_holdings_digest,
            last_error: None,
        })
    }
}

/// Serializable durable snapshot of Paper Engine state persisted in SQLite or auto-save file.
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

struct LoadedBaseMeta {
    generation_id: Option<Uuid>,
    previous_generation_id: Option<Uuid>,
}

struct JournalReplayOutcome {
    stale_precompaction: bool,
    last_seq: u64,
}

/// Lightweight O(1) descriptor captured under the Paper Engine mutex so backup export can read
/// and merge the persisted base + journal files completely off-lock without cloning history (`X1-18`).
pub(super) struct DiskSaveHandle {
    pub(super) path: PathBuf,
    pub(super) journal_path: PathBuf,
    pub(super) generation_id: Uuid,
    pub(super) expected_journal_seq: u64,
    pub(super) config: super::PaperEngineConfig,
    pub(super) calendar: om_broker::MarketCalendar,
    pub(super) now_utc: DateTime<Utc>,
}

impl PaperState {
    pub(super) fn has_save_target(&self) -> bool {
        self.save_target.is_some()
    }

    pub(super) fn disk_save_handle(&self) -> Option<DiskSaveHandle> {
        let target = self.save_target.as_ref()?;
        if target.last_error.is_some() {
            return None;
        }
        Some(DiskSaveHandle {
            path: target.path.clone(),
            journal_path: target.journal_path.clone(),
            generation_id: target.generation_id,
            expected_journal_seq: target.journal_seq,
            config: self.config.clone(),
            calendar: self.calendar.clone(),
            now_utc: self.now_utc,
        })
    }

    /// Materializes a consistent envelope JSON purely from on-disk base + journal files without
    /// holding the live Paper Engine mutex (`X1-18`).
    ///
    /// Verifies that the on-disk base matches `handle.generation_id` and that the delta journal
    /// replays cleanly through at least `handle.expected_journal_seq` so a missing or truncated
    /// journal can never silently export a stale base (`X4-7`).
    pub(super) fn materialize_disk_envelope_off_lock(
        handle: &DiskSaveHandle,
        saved_utc: DateTime<Utc>,
    ) -> Result<String, StorageError> {
        let raw = std::fs::read_to_string(&handle.path).map_err(io_error)?;
        let mut temp = PaperState {
            config: handle.config.clone(),
            calendar: handle.calendar.clone(),
            save_target: None,
            now_utc: handle.now_utc,
            next_order_seq: 1,
            next_trade_seq: 1,
            instruments: HashMap::new(),
            quote_books: HashMap::new(),
            orders: Vec::new(),
            active_orders_by_symbol: HashMap::new(),
            expiring_orders: std::collections::BTreeMap::new(),
            trades: Vec::new(),
            fill_events: Vec::new(),
            event_queue: std::collections::VecDeque::new(),
            positions: HashMap::new(),
            positions_by_symbol: HashMap::new(),
            holdings: Vec::new(),
            total_charges: Money::ZERO,
            equity_cash: handle.config.starting_cash,
            commodity_cash: handle.config.commodity_cash,
            place_faults: std::collections::VecDeque::new(),
            modify_faults: std::collections::VecDeque::new(),
            cancel_faults: std::collections::VecDeque::new(),
        };
        let meta = temp.restore_base_json_only(&raw)?;
        if meta.generation_id != Some(handle.generation_id) {
            return Err(StorageError::Domain(format!(
                "paper base generation changed during export: on-disk={:?}, expected={}",
                meta.generation_id, handle.generation_id
            )));
        }
        if handle.expected_journal_seq > 0 {
            if !handle.journal_path.exists() {
                return Err(StorageError::Domain(format!(
                    "paper journal '{}' missing while expected committed seq is {}",
                    handle.journal_path.display(),
                    handle.expected_journal_seq
                )));
            }
            let outcome = temp.replay_journal_file(&handle.journal_path, &meta)?;
            if outcome.stale_precompaction {
                return Err(StorageError::Domain(format!(
                    "paper journal '{}' is stale pre-compaction while expected seq is {}",
                    handle.journal_path.display(),
                    handle.expected_journal_seq
                )));
            }
            if outcome.last_seq < handle.expected_journal_seq {
                return Err(StorageError::Domain(format!(
                    "paper journal '{}' ended at seq {} before committed seq {}",
                    handle.journal_path.display(),
                    outcome.last_seq,
                    handle.expected_journal_seq
                )));
            }
        } else if handle.journal_path.exists() {
            let _ = temp.replay_journal_file(&handle.journal_path, &meta)?;
        }
        temp.to_saved_json(saved_utc)
    }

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

    /// Serializes a previously cloned snapshot outside the Paper Engine mutex (`X1-18`).
    pub(super) fn serialize_envelope_json(
        account_id: String,
        charge_schedule_version: String,
        saved_utc: DateTime<Utc>,
        state: PaperStateSnapshot,
    ) -> Result<String, StorageError> {
        Ok(serde_json::to_string(&Envelope {
            schema_version: PAPER_SNAPSHOT_SCHEMA,
            account_id,
            mode: TradingMode::Paper,
            saved_utc,
            charge_schedule_version,
            generation_id: Some(Uuid::new_v4()),
            previous_generation_id: None,
            state,
        })?)
    }

    /// The current state as envelope JSON.
    pub(super) fn to_saved_json(&self, saved_utc: DateTime<Utc>) -> Result<String, StorageError> {
        self.to_saved_json_with_generation(saved_utc, Uuid::new_v4(), None)
    }

    fn to_saved_json_with_generation(
        &self,
        saved_utc: DateTime<Utc>,
        generation_id: Uuid,
        previous_generation_id: Option<Uuid>,
    ) -> Result<String, StorageError> {
        Ok(serde_json::to_string(&Envelope {
            schema_version: PAPER_SNAPSHOT_SCHEMA,
            account_id: self.config.account_id.clone(),
            mode: TradingMode::Paper,
            saved_utc,
            charge_schedule_version: self.config.charges.version.clone(),
            generation_id: Some(generation_id),
            previous_generation_id,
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
        let _ = self.restore_base_json_only(raw)?;
        self.now_utc = self.now_utc.max(now_utc);
        let now_utc = self.now_utc;
        expire_due_orders(self, now_utc);
        Ok(())
    }

    fn restore_base_json_only(&mut self, raw: &str) -> Result<LoadedBaseMeta, StorageError> {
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
        Ok(LoadedBaseMeta {
            generation_id: saved.generation_id,
            previous_generation_id: saved.previous_generation_id,
        })
    }

    fn replay_journal_file(
        &mut self,
        journal_path: &Path,
        base_meta: &LoadedBaseMeta,
    ) -> Result<JournalReplayOutcome, StorageError> {
        let raw_bytes = std::fs::read(journal_path).map_err(io_error)?;
        if raw_bytes.is_empty() {
            return Ok(JournalReplayOutcome {
                stale_precompaction: false,
                last_seq: 0,
            });
        }

        // Split into complete newline-terminated lines vs an optional trailing torn line lacking
        // `\n` (which represents an uncommitted append interrupted by crash/power loss).
        let (complete_slice, has_torn_tail) = match raw_bytes.iter().rposition(|&b| b == b'\n') {
            Some(pos) => {
                let tail = &raw_bytes[pos + 1..];
                let torn = tail.iter().any(|b| !b.is_ascii_whitespace());
                (&raw_bytes[..=pos], torn)
            }
            None => {
                // Entire journal is a single partial line with no newline -> uncommitted tail.
                (
                    &raw_bytes[..0],
                    raw_bytes.iter().any(|b| !b.is_ascii_whitespace()),
                )
            }
        };
        if has_torn_tail {
            eprintln!(
                "om-risk: dropping uncommitted trailing torn line from paper journal '{}'",
                journal_path.display()
            );
        }
        if complete_slice.is_empty() {
            return Ok(JournalReplayOutcome {
                stale_precompaction: false,
                last_seq: 0,
            });
        }

        let complete_str = std::str::from_utf8(complete_slice).map_err(|e| {
            StorageError::Domain(format!("paper journal contains non-UTF8 bytes: {e}"))
        })?;

        let mut expected_seq = 1u64;
        let mut records = Vec::new();
        for (line_idx, line) in complete_str.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let rec: JournalRecord = serde_json::from_str(line).map_err(|e| {
                StorageError::Domain(format!(
                    "paper journal corrupted at line {}: {e}",
                    line_idx + 1
                ))
            })?;
            if rec.schema_version != PAPER_JOURNAL_SCHEMA {
                return Err(StorageError::Domain(format!(
                    "paper journal refused: schema version {} != {}",
                    rec.schema_version, PAPER_JOURNAL_SCHEMA
                )));
            }
            if rec.mode != TradingMode::Paper {
                return Err(StorageError::Domain(format!(
                    "paper journal refused: mode {:?} != Paper",
                    rec.mode
                )));
            }
            if rec.account_id != self.config.account_id {
                return Err(StorageError::Domain(format!(
                    "paper journal refused: account {} != {}",
                    rec.account_id, self.config.account_id
                )));
            }
            if rec.seq != expected_seq {
                return Err(StorageError::Domain(format!(
                    "paper journal sequence gap at line {}: found {}, expected {}",
                    line_idx + 1,
                    rec.seq,
                    expected_seq
                )));
            }
            let actual_digest = hex_sha256(&serde_json::to_vec(&rec.delta)?);
            if actual_digest != rec.payload_sha256 {
                return Err(StorageError::Domain(format!(
                    "paper journal checksum mismatch at seq {}",
                    rec.seq
                )));
            }
            // Generation check:
            // - Matches `base.previous_generation_id`: crash occurred after base rename and before
            //   journal unlink; caller will durably unlink this stale journal BEFORE advancing to
            //   any newer base generation (`X2-5`).
            // - Matches `base.generation_id`: active journal -> replay.
            // - Anything else: mismatched/foreign journal -> refuse fail-closed!
            if base_meta.previous_generation_id == Some(rec.generation_id)
                && base_meta.generation_id != Some(rec.generation_id)
            {
                return Ok(JournalReplayOutcome {
                    stale_precompaction: true,
                    last_seq: 0,
                });
            }
            if base_meta.generation_id != Some(rec.generation_id) {
                return Err(StorageError::Domain(format!(
                    "paper journal generation mismatch at seq {}: journal={}, base={:?}",
                    rec.seq, rec.generation_id, base_meta.generation_id
                )));
            }
            records.push(rec);
            expected_seq += 1;
        }

        let last_seq = records.last().map_or(0, |r| r.seq);
        let replayed = records.len();
        for rec in records {
            self.apply_journal_delta(rec.delta)?;
        }
        if replayed > 0 {
            self.rebuild_indexes();
        }
        let _ = has_torn_tail;
        Ok(JournalReplayOutcome {
            stale_precompaction: false,
            last_seq,
        })
    }

    fn apply_journal_delta(&mut self, delta: JournalDelta) -> Result<(), StorageError> {
        self.now_utc = delta.now_utc;
        self.next_order_seq = delta.next_order_seq;
        self.next_trade_seq = delta.next_trade_seq;
        for (idx, ord) in delta.upserted_orders {
            if idx < self.orders.len() {
                self.orders[idx] = ord;
            } else if idx == self.orders.len() {
                self.orders.push(ord);
            } else {
                return Err(StorageError::Domain(format!(
                    "paper journal order index {idx} out of bounds (len={})",
                    self.orders.len()
                )));
            }
        }
        self.trades.extend(delta.new_trades);
        self.fill_events.extend(delta.new_fill_events);
        for key in delta.removed_positions {
            self.positions.remove(&key);
        }
        for pos in delta.upserted_positions {
            let key = PositionKey {
                exchange: pos.exchange,
                tradingsymbol: pos.tradingsymbol.clone(),
                product: pos.product,
            };
            self.positions.insert(key, pos);
        }
        if let Some(holdings) = delta.holdings {
            self.holdings = holdings;
        }
        self.total_charges = delta.total_charges;
        self.equity_cash = delta.equity_cash;
        self.commodity_cash = delta.commodity_cash;
        Ok(())
    }

    /// Turns on automatic saves (base snapshot + O(1) append-only delta journal) and writes a clean
    /// compacted base snapshot so a bad path fails immediately at startup.
    pub(super) fn enable_auto_save(&mut self, path: &Path) -> Result<(), StorageError> {
        let startup_now = self.now_utc;
        let jpath = journal_path_for(path);

        // Refuse an orphan journal when its matching base snapshot is missing (never overwrite
        // or silently invent an empty base!).
        if !path.exists() && jpath.exists() {
            return Err(StorageError::Domain(format!(
                "paper journal '{}' exists without its matching base snapshot '{}'",
                jpath.display(),
                path.display()
            )));
        }

        let prev_gen = if path.exists() {
            let raw = std::fs::read_to_string(path).map_err(io_error)?;
            let meta = self.restore_base_json_only(&raw)?;
            if jpath.exists() {
                let outcome = self.replay_journal_file(&jpath, &meta)?;
                if outcome.stale_precompaction {
                    // Durably retire the already-compacted stale journal BEFORE publishing any
                    // newer base generation so a second crash in this window never orphans it
                    // two generations behind (`X2-5`).
                    remove_and_sync_dir(&jpath)?;
                }
            }
            meta.generation_id
        } else {
            None
        };

        self.now_utc = self.now_utc.max(startup_now);
        let effective_now = self.now_utc;
        expire_due_orders(self, effective_now);

        let new_gen = Uuid::new_v4();
        let json = self.to_saved_json_with_generation(self.now_utc, new_gen, prev_gen)?;
        write_atomically(path, &json)?;
        remove_and_sync_dir(&jpath)?;
        self.save_target = Some(SaveTarget::snapshot_tracking_from(
            self,
            path.to_path_buf(),
            new_gen,
        )?);
        Ok(())
    }

    /// Saves after a change using an O(1) delta append, compacting periodically or when recovering
    /// from a prior outage. Failure is recorded and announced once per outage.
    pub(super) fn auto_save(&mut self) {
        if self.save_target.is_none() {
            return;
        }
        let was_healthy = self
            .save_target
            .as_ref()
            .is_some_and(|t| t.last_error.is_none());
        let need_compact = self.save_target.as_ref().is_some_and(|t| {
            t.last_error.is_some() || t.journal_entries >= JOURNAL_COMPACT_THRESHOLD
        });

        let result = if need_compact {
            self.compact_snapshot()
        } else {
            self.append_journal_delta()
        };

        let error = result.err().map(|e| e.to_string());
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

    fn compact_snapshot(&mut self) -> Result<(), StorageError> {
        let (path, prev_gen) = {
            let target = self
                .save_target
                .as_ref()
                .ok_or_else(|| StorageError::Domain("missing save target".into()))?;
            (target.path.clone(), target.generation_id)
        };
        let jpath = journal_path_for(&path);
        let new_gen = Uuid::new_v4();
        let json = self.to_saved_json_with_generation(self.now_utc, new_gen, Some(prev_gen))?;
        write_atomically(&path, &json)?;
        remove_and_sync_dir(&jpath)?;
        self.save_target = Some(SaveTarget::snapshot_tracking_from(self, path, new_gen)?);
        Ok(())
    }

    fn append_journal_delta(&mut self) -> Result<(), StorageError> {
        let account_id = self.config.account_id.clone();
        let target = self
            .save_target
            .as_mut()
            .ok_or_else(|| StorageError::Domain("missing save target".into()))?;

        // Collect every order that was active at the last save OR newly added since then.
        let mut upserted_orders = Vec::new();
        let mut next_active = BTreeSet::new();
        for &idx in &target.tracked_active_orders {
            if let Some(ord) = self.orders.get(idx) {
                upserted_orders.push((idx, ord.clone()));
                if !ord.is_terminal() {
                    next_active.insert(idx);
                }
            }
        }
        for (idx, ord) in self
            .orders
            .iter()
            .enumerate()
            .skip(target.persisted_order_count)
        {
            upserted_orders.push((idx, ord.clone()));
            if !ord.is_terminal() {
                next_active.insert(idx);
            }
        }

        let new_trades = self.trades[target.persisted_trade_count..].to_vec();
        let new_fill_events = self.fill_events[target.persisted_fill_count..].to_vec();

        // Diff positions by SHA-256 digest so only modified/added/removed rows hit disk.
        let mut upserted_positions = Vec::new();
        let mut next_pos_digests = HashMap::with_capacity(self.positions.len());
        for (k, pos) in &self.positions {
            let digest = json_sha256(pos)?;
            if target.persisted_position_digests.get(k) != Some(&digest) {
                upserted_positions.push(pos.clone());
            }
            next_pos_digests.insert(k.clone(), digest);
        }
        let removed_positions: Vec<PositionKey> = target
            .persisted_position_digests
            .keys()
            .filter(|k| !self.positions.contains_key(*k))
            .cloned()
            .collect();

        let holdings_digest = json_sha256(&self.holdings)?;
        let holdings =
            (holdings_digest != target.persisted_holdings_digest).then(|| self.holdings.clone());

        let delta = JournalDelta {
            now_utc: self.now_utc,
            next_order_seq: self.next_order_seq,
            next_trade_seq: self.next_trade_seq,
            upserted_orders,
            new_trades,
            new_fill_events,
            upserted_positions,
            removed_positions,
            holdings,
            total_charges: self.total_charges,
            equity_cash: self.equity_cash,
            commodity_cash: self.commodity_cash,
        };
        let payload_sha256 = hex_sha256(&serde_json::to_vec(&delta)?);
        let next_seq = target.journal_seq + 1;
        let record = JournalRecord {
            schema_version: PAPER_JOURNAL_SCHEMA,
            account_id,
            mode: TradingMode::Paper,
            generation_id: target.generation_id,
            seq: next_seq,
            payload_sha256,
            delta,
        };
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');

        if !target.path.exists() {
            return Err(StorageError::Domain(format!(
                "paper save base snapshot missing at {}",
                target.path.display()
            )));
        }
        let mut file = open_journal_append_0600(&target.journal_path)?;
        file.write_all(line.as_bytes()).map_err(io_error)?;
        file.sync_data().map_err(io_error)?;

        // Update tracking cursors ONLY AFTER durable disk sync succeeded!
        target.journal_seq = next_seq;
        target.journal_entries += 1;
        target.persisted_order_count = self.orders.len();
        target.tracked_active_orders = next_active;
        target.persisted_trade_count = self.trades.len();
        target.persisted_fill_count = self.fill_events.len();
        target.persisted_position_digests = next_pos_digests;
        target.persisted_holdings_digest = holdings_digest;
        Ok(())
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

fn journal_path_for(base_path: &Path) -> PathBuf {
    let mut os = base_path.as_os_str().to_os_string();
    os.push(".journal.ndjson");
    PathBuf::from(os)
}

fn json_sha256<T: Serialize>(value: &T) -> Result<[u8; 32], StorageError> {
    let bytes = serde_json::to_vec(value)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hasher.finalize().into())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn open_journal_append_0600(path: &Path) -> Result<File, StorageError> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(io_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(io_error)?;
    }
    Ok(file)
}

fn remove_and_sync_dir(path: &Path) -> Result<(), StorageError> {
    match std::fs::remove_file(path) {
        Ok(()) => sync_parent_dir(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

fn sync_parent_dir(path: &Path) -> Result<(), StorageError> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    File::open(dir).and_then(|d| d.sync_all()).map_err(io_error)
}

/// Writes a temporary file, syncs it, renames it over `path`, then syncs the directory so the
/// rename itself survives a power loss.
fn write_atomically(path: &Path, json: &str) -> Result<(), StorageError> {
    let tmp = path.with_extension("json.tmp");
    let mut file = File::create(&tmp).map_err(io_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(io_error)?;
    }
    file.write_all(json.as_bytes()).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    std::fs::rename(&tmp, path).map_err(io_error)?;
    sync_parent_dir(path)
}

fn io_error(e: std::io::Error) -> StorageError {
    StorageError::Domain(format!("paper save: {e}"))
}
