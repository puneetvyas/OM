//! Durable reservations taken before an order is sent, shared by every desktop window.
//!
//! [`OrderReservationStore`] holds one placement per account. `modify_reservation` uses a second
//! store of the same kind to hold one modify per order.

use crate::ipc_bridge::resolve_socket_from_env;
use crate::sanitize_label_part;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

/// Durable reservation record persisted before confirmed order dispatch and retained across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderLatchRecord {
    pub request_id: String,
    pub summary: String,
    pub status: String,
    pub latched_utc: String,
    /// The order version a modify was sent against. Absent for a placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_version: Option<u64>,
}

impl OrderLatchRecord {
    /// A record for a dispatch that is about to start.
    pub fn in_flight(request_id: String, summary: String, sent_version: Option<u64>) -> Self {
        Self {
            request_id,
            summary,
            status: "in_flight".to_string(),
            latched_utc: Utc::now().to_rfc3339(),
            sent_version,
        }
    }

    fn become_unknown(&mut self, summary: &str) {
        self.summary = summary.to_string();
        self.status = "unknown".to_string();
        self.latched_utc = Utc::now().to_rfc3339();
    }
}

/// Result of a manual clear. Absence is not ownership: `finish_dispatch` removes a definite
/// outcome before the command returns, so the desktop must be able to drop its local mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ManualClearOutcome {
    Cleared,
    NotFound,
    OwnedByOther { request_id: String },
}

/// Structured error distinguishing reservation conflicts from unreadable/corrupt storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatchStoreError {
    Conflict(String),
    Storage(String),
}

impl LatchStoreError {
    pub fn message(&self) -> &str {
        match self {
            Self::Conflict(m) | Self::Storage(m) => m,
        }
    }
}

/// Cross-process atomic native reservation authority preventing concurrent dispatches across
/// windows AND separate desktop processes, preserving ambiguous (exit-7 / interrupted) outcomes
/// durably across crashes and restarts.
/// Uses an OS file lock (`File::lock`), reloads JSON from disk on every operation (no stale cache),
/// and holds a per-account OS dispatch lease (`<acct>.dispatch.lock`) for the exact lifetime of
/// every live dispatch so `manual_clear` never relies on wall-clock heuristics.
pub struct OrderReservationStore {
    path: PathBuf,
    inner: Mutex<()>,
    active_dispatches: Mutex<HashSet<String>>,
}

impl Default for OrderReservationStore {
    fn default() -> Self {
        Self::beside_socket("desktop-order-latches.json")
    }
}

/// A live dispatch that owns its reservation. If it is dropped without [`Self::finish`], the
/// record stays and reads as abandoned.
pub struct Dispatch<'s> {
    store: &'s OrderReservationStore,
    key: String,
    request_id: String,
    summary: String,
    lease: std::fs::File,
}

impl Dispatch<'_> {
    /// Releases the reservation, or keeps it as unknown if the outcome is not certain.
    pub fn finish(self, is_ambiguous: bool) {
        self.store.finish_dispatch(
            &self.key,
            &self.request_id,
            &self.summary,
            is_ambiguous,
            self.lease,
        );
    }
}

impl OrderReservationStore {
    /// A store in the directory of the service's socket.
    pub(crate) fn beside_socket(file_name: &str) -> Self {
        let path = resolve_socket_from_env()
            .ok()
            .and_then(|sock| sock.parent().map(|p| p.join(file_name)))
            .unwrap_or_else(|| std::env::temp_dir().join(format!("om-{file_name}")));
        Self::with_path(path)
    }

    /// As [`Self::try_acquire`], returning a guard that knows what it reserved.
    pub fn begin(
        &self,
        key: &str,
        record: OrderLatchRecord,
    ) -> Result<Dispatch<'_>, LatchStoreError> {
        let (request_id, summary) = (record.request_id.clone(), record.summary.clone());
        let lease = self.try_acquire(key, record)?;
        Ok(Dispatch {
            store: self,
            key: key.to_string(),
            request_id,
            summary,
            lease,
        })
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(()),
            active_dispatches: Mutex::new(HashSet::new()),
        }
    }

    fn dispatch_lock_path(&self, account_id: &str) -> PathBuf {
        let safe = sanitize_label_part(account_id);
        let name = if safe.is_empty() {
            "default.dispatch.lock".to_string()
        } else {
            format!("{safe}.dispatch.lock")
        };
        match self.path.parent() {
            Some(parent) => parent.join(name),
            None => PathBuf::from(name),
        }
    }

    /// Call while holding the store's lock. Leases are only opened under it, so nobody can be left
    /// holding a deleted one. A file that stays behind is harmless.
    fn remove_lease_file(&self, key: &str) {
        let _ = std::fs::remove_file(self.dispatch_lock_path(key));
    }

    fn is_dispatch_live(&self, account_id: &str) -> Result<bool, LatchStoreError> {
        if let Ok(active) = self.active_dispatches.lock() {
            if active.contains(account_id) {
                return Ok(true);
            }
        }
        let dpath = self.dispatch_lock_path(account_id);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&dpath)
            .map_err(|e| {
                LatchStoreError::Storage(format!(
                    "failed to open dispatch lock {}: {e}",
                    dpath.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(LatchStoreError::Storage(format!(
                "failed to probe dispatch lock {}: {e}",
                dpath.display()
            ))),
        }
    }

    fn with_locked_file<T>(
        &self,
        f: impl FnOnce(&Path) -> Result<T, LatchStoreError>,
    ) -> Result<T, LatchStoreError> {
        let _guard = self
            .inner
            .lock()
            .map_err(|_| LatchStoreError::Storage("order reservation mutex poisoned".into()))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                LatchStoreError::Storage(format!(
                    "failed to create latch directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                LatchStoreError::Storage(format!(
                    "failed to open latch lockfile {}: {e}",
                    lock_path.display()
                ))
            })?;
        lock_file.lock().map_err(|e| {
            LatchStoreError::Storage(format!(
                "failed to acquire OS lock {}: {e}",
                lock_path.display()
            ))
        })?;
        let res = f(&self.path);
        drop(lock_file);
        res
    }

    fn read_map(path: &Path) -> Result<HashMap<String, OrderLatchRecord>, LatchStoreError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
                LatchStoreError::Storage(format!(
                    "failed to parse order latch store {}: {e}",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(LatchStoreError::Storage(format!(
                "failed to read order latch store {}: {e}",
                path.display()
            ))),
        }
    }

    fn persist(
        map: &HashMap<String, OrderLatchRecord>,
        path: &Path,
    ) -> Result<(), LatchStoreError> {
        let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(map).map_err(|e| {
            LatchStoreError::Storage(format!("failed to serialize latch store: {e}"))
        })?;
        std::fs::write(&tmp, bytes).map_err(|e| {
            LatchStoreError::Storage(format!("failed to write temp latch {}: {e}", tmp.display()))
        })?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            LatchStoreError::Storage(format!(
                "failed to commit latch store {}: {e}",
                path.display()
            ))
        })
    }

    /// Atomically reserves `account_id` for `record.request_id`, acquires the per-account OS
    /// dispatch lease, and persists to disk BEFORE IPC dispatch.
    /// Fails closed on conflicts (`Conflict`) or IO/parse errors (`Storage`).
    pub fn try_acquire(
        &self,
        account_id: &str,
        record: OrderLatchRecord,
    ) -> Result<std::fs::File, LatchStoreError> {
        self.with_locked_file(|path| {
            let mut map = Self::read_map(path)?;
            if let Some(existing) = map.get(account_id) {
                if existing.request_id != record.request_id {
                    return Err(LatchStoreError::Conflict(format!(
                        "another order ({}, request_id={}) is already reserved/unresolved for account '{account_id}'",
                        existing.summary, existing.request_id
                    )));
                }
            }
            if let Ok(active) = self.active_dispatches.lock() {
                if active.contains(account_id) {
                    return Err(LatchStoreError::Conflict(format!(
                        "an order dispatch is already actively in flight for account '{account_id}'"
                    )));
                }
            }
            let dpath = self.dispatch_lock_path(account_id);
            let lease_file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&dpath)
                .map_err(|e| {
                    LatchStoreError::Storage(format!(
                        "failed to open dispatch lease {}: {e}",
                        dpath.display()
                    ))
                })?;
            match lease_file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(LatchStoreError::Conflict(format!(
                        "an order dispatch is already actively in flight in another window/process for account '{account_id}'"
                    )));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(LatchStoreError::Storage(format!(
                        "failed to acquire dispatch lease {}: {e}",
                        dpath.display()
                    )));
                }
            }
            map.insert(account_id.to_string(), record);
            Self::persist(&map, path)?;
            if let Ok(mut active) = self.active_dispatches.lock() {
                active.insert(account_id.to_string());
            }
            Ok(lease_file)
        })
    }

    /// Completes a live dispatch under the OS lock with strict `request_id` ownership verification.
    /// Keeps the reservation durably as `status: "unknown"` on ambiguous outcomes.
    pub fn finish_dispatch(
        &self,
        account_id: &str,
        request_id: &str,
        summary: &str,
        is_ambiguous: bool,
        lease_file: std::fs::File,
    ) {
        let _ = self.with_locked_file(|path| {
            let mut map = Self::read_map(path)?;
            let Some(record) = map
                .get_mut(account_id)
                .filter(|r| r.request_id == request_id)
            else {
                return Ok(());
            };
            if is_ambiguous {
                record.become_unknown(summary);
            } else {
                map.remove(account_id);
                self.remove_lease_file(account_id);
            }
            Self::persist(&map, path)
        });
        if let Ok(mut active) = self.active_dispatches.lock() {
            active.remove(account_id);
        }
        drop(lease_file);
    }

    /// Records an ambiguous/unknown outcome only when `request_id` still owns the reservation.
    pub fn mark_unknown(&self, account_id: &str, request_id: &str, summary: &str) {
        let _ = self.with_locked_file(|path| {
            let mut map = Self::read_map(path)?;
            let Some(record) = map
                .get_mut(account_id)
                .filter(|r| r.request_id == request_id)
            else {
                return Ok(());
            };
            record.become_unknown(summary);
            Self::persist(&map, path)
        });
    }

    /// Manually clears an abandoned or `unknown` reservation ONLY if no live dispatch owns the
    /// account AND the stored `request_id` matches. Zero wall-clock heuristics.
    /// Ownership is decided before the live-dispatch check: a missing record is `NotFound` and a
    /// different owner is `OwnedByOther`, even if another process currently holds the lease.
    /// A live dispatch is an error only when this `request_id` still owns the record.
    pub fn manual_clear(
        &self,
        account_id: &str,
        request_id: &str,
    ) -> Result<ManualClearOutcome, String> {
        self.with_locked_file(|path| {
            let mut map = Self::read_map(path)?;
            match map.get(account_id) {
                None => Ok(ManualClearOutcome::NotFound),
                Some(existing) if existing.request_id != request_id => {
                    Ok(ManualClearOutcome::OwnedByOther {
                        request_id: existing.request_id.clone(),
                    })
                }
                Some(_) => {
                    if self.is_dispatch_live(account_id)? {
                        return Err(LatchStoreError::Conflict(
                            "cannot clear reservation while order dispatch is still actively in flight; wait for its outcome first".into(),
                        ));
                    }
                    map.remove(account_id);
                    self.remove_lease_file(account_id);
                    Self::persist(&map, path)?;
                    Ok(ManualClearOutcome::Cleared)
                }
            }
        })
        .map_err(|e| e.message().to_string())
    }

    /// Reads the latest reservation record for `account_id` directly from disk under the OS lock.
    /// `Ok(None)` is a definite absence. Storage and lock errors stay `Err` so callers do not
    /// treat an unreadable store as "no reservation".
    /// Reports crash-abandoned `in_flight` records as `status: "abandoned"` when no live OS lease exists.
    pub fn get(&self, account_id: &str) -> Result<Option<OrderLatchRecord>, String> {
        self.with_locked_file(|path| {
            let record = Self::read_map(path)?.remove(account_id);
            record.map(|r| self.as_seen_now(account_id, r)).transpose()
        })
        .map_err(|e| e.message().to_string())
    }

    /// Every record, read as [`Self::get`] reads one.
    pub(crate) fn all(&self) -> Result<Vec<(String, OrderLatchRecord)>, String> {
        self.with_locked_file(|path| {
            Self::read_map(path)?
                .into_iter()
                .map(|(key, record)| {
                    let record = self.as_seen_now(&key, record)?;
                    Ok((key, record))
                })
                .collect()
        })
        .map_err(|e| e.message().to_string())
    }

    /// Call while holding the store's lock.
    fn as_seen_now(
        &self,
        key: &str,
        mut record: OrderLatchRecord,
    ) -> Result<OrderLatchRecord, LatchStoreError> {
        if record.status == "in_flight" && !self.is_dispatch_live(key)? {
            record.status = "abandoned".to_string();
        }
        Ok(record)
    }
}

/// Returns the durable native order reservation/latch for `account_id`, if any.
#[tauri::command]
pub(crate) fn get_order_latch(
    app: AppHandle,
    account_id: String,
) -> Result<Option<OrderLatchRecord>, String> {
    app.state::<OrderReservationStore>().get(&account_id)
}

/// Manually clears an abandoned/unknown native order reservation only when no live dispatch owns
/// it AND `request_id` matches.
#[tauri::command]
pub(crate) fn clear_order_latch(
    app: AppHandle,
    account_id: String,
    request_id: String,
) -> Result<ManualClearOutcome, String> {
    app.state::<OrderReservationStore>()
        .manual_clear(&account_id, &request_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_reservation_store_persists_atomically_blocks_second_window_and_survives_restart() {
        let dir = std::env::temp_dir().join(format!("om-latch-test-{}", Uuid::new_v4()));
        let path = dir.join("latches.json");
        let rec_a = OrderLatchRecord::in_flight("req-A".into(), "Buy 1 NSE:INFY".into(), None);
        let rec_b = OrderLatchRecord::in_flight("req-B".into(), "Sell 1 NSE:TCS".into(), None);

        let store_a = OrderReservationStore::with_path(path.clone());
        let store_b = OrderReservationStore::with_path(path.clone());
        // Both independent instances observe an empty file first (simulating two processes!).
        assert!(store_a.get("ACC-1").unwrap().is_none());
        assert!(store_b.get("ACC-1").unwrap().is_none());
        let lease_a = store_a.try_acquire("ACC-1", rec_a.clone()).unwrap();
        // Store B reloads from disk under OS lock and immediately sees store A's reservation!
        assert!(matches!(
            store_b.try_acquire("ACC-1", rec_b.clone()),
            Err(LatchStoreError::Conflict(_))
        ));
        // While dispatch lease is live, manual_clear refuses the owning request!
        // A different request is OwnedByOther, not a live-dispatch error, even while the lease is held.
        assert!(store_a.manual_clear("ACC-1", "req-A").is_err());
        assert!(store_b.manual_clear("ACC-1", "req-A").is_err());
        assert!(matches!(
            store_b.manual_clear("ACC-1", "req-OTHER"),
            Ok(ManualClearOutcome::OwnedByOther { .. })
        ));
        // Wrong request_id cannot overwrite or clear req-A.
        store_b.mark_unknown("ACC-1", "req-B", "Sell 1 NSE:TCS");
        assert_eq!(store_b.get("ACC-1").unwrap().unwrap().status, "in_flight");
        assert_eq!(store_b.get("ACC-1").unwrap().unwrap().request_id, "req-A");
        // Different account is independent. A definite finish removes the record, so a later
        // clear of that request is NotFound rather than a failed clear.
        let lease_b2 = store_b.try_acquire("ACC-2", rec_b.clone()).unwrap();
        store_b.finish_dispatch("ACC-2", "req-B", "Sell 1 NSE:TCS", false, lease_b2);
        assert!(matches!(
            store_b.manual_clear("ACC-2", "req-B"),
            Ok(ManualClearOutcome::NotFound)
        ));
        // A lease with no reservation record is still NotFound. The live check must not hide absence.
        let empty_lock = store_b.dispatch_lock_path("ACC-EMPTY");
        let empty_lease = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&empty_lock)
            .unwrap();
        empty_lease.lock().unwrap();
        assert!(matches!(
            store_b.manual_clear("ACC-EMPTY", "req-missing"),
            Ok(ManualClearOutcome::NotFound)
        ));
        drop(empty_lease);

        // Simulate crash mid-dispatch: drop lease_a without finish_dispatch, open fresh store.
        drop(lease_a);
        let store_a_after_crash = OrderReservationStore::with_path(path.clone());
        // Fresh process sees status == "abandoned" (no live OS lease) and allows manual clear!
        assert_eq!(
            store_a_after_crash.get("ACC-1").unwrap().unwrap().status,
            "abandoned"
        );
        assert!(matches!(
            store_a_after_crash.try_acquire("ACC-1", rec_b.clone()),
            Err(LatchStoreError::Conflict(_))
        ));
        assert!(matches!(
            store_a_after_crash.manual_clear("ACC-1", "req-B"),
            Ok(ManualClearOutcome::OwnedByOther { .. })
        ));
        assert!(matches!(
            store_a_after_crash.manual_clear("ACC-1", "req-A"),
            Ok(ManualClearOutcome::Cleared)
        ));
        assert!(matches!(
            store_a_after_crash.manual_clear("ACC-1", "req-A"),
            Ok(ManualClearOutcome::NotFound)
        ));

        // Ambiguous exit-7 transitions to unknown and stays locked across restart.
        let lease_a2 = store_a_after_crash.try_acquire("ACC-1", rec_a).unwrap();
        store_a_after_crash.finish_dispatch("ACC-1", "req-A", "Buy 1 NSE:INFY", true, lease_a2);
        let after_unknown = OrderReservationStore::with_path(path);
        assert_eq!(
            after_unknown.get("ACC-1").unwrap().unwrap().status,
            "unknown"
        );
        assert!(matches!(
            after_unknown.try_acquire("ACC-1", rec_b.clone()),
            Err(LatchStoreError::Conflict(_))
        ));
        assert!(matches!(
            after_unknown.manual_clear("ACC-1", "req-A"),
            Ok(ManualClearOutcome::Cleared)
        ));
        let lease_final = after_unknown.try_acquire("ACC-1", rec_b.clone()).unwrap();
        after_unknown.finish_dispatch("ACC-1", "req-B", "Sell 1 NSE:TCS", false, lease_final);

        // Corrupt JSON fails closed with LatchStoreError::Storage (never Conflict), and a read
        // error stays distinct from a definite empty store.
        let corrupt_path = dir.join("corrupt.json");
        std::fs::write(&corrupt_path, b"{not valid json").unwrap();
        let corrupt_store = OrderReservationStore::with_path(corrupt_path);
        assert!(matches!(
            corrupt_store.try_acquire("ACC-1", rec_b),
            Err(LatchStoreError::Storage(_))
        ));
        assert!(corrupt_store.get("ACC-1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
