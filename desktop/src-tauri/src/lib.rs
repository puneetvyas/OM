//! Tauri v2 shell entry point for the OM Desktop Terminal (`ADR-03`, `ADR-06`, `ADR-28`).

pub mod ipc_bridge;

use chrono::Utc;
use ipc_bridge::{
    resolve_runtime_env, resolve_socket_from_env, send_command_to_daemon, RuntimeEnvInfo,
    DEFAULT_IPC_TIMEOUT,
};
use om_domain::TradingMode;
use om_ipc::{exit_codes, location, IpcCommand, IpcResponse};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use uuid::Uuid;

static WINDOW_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct HaltShortcutState(Mutex<Option<Shortcut>>);

/// Cross-process proof that a desktop document is still open.
/// Each registered window holds an OS file lock until it unregisters or the process exits.
/// Another process observes that lock with `try_lock`; a missing holder is the only proof the owner is gone.
struct DesktopWindows {
    dir: PathBuf,
    /// Window instance id → lock file held for the document lifetime.
    held: Mutex<HashMap<String, std::fs::File>>,
    /// Tauri label → window instance id, so a destroyed window releases its lock.
    labels: Mutex<HashMap<String, String>>,
}

impl DesktopWindows {
    fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            held: Mutex::new(HashMap::new()),
            labels: Mutex::new(HashMap::new()),
        }
    }

    fn lock_path(&self, window_id: &str) -> Result<PathBuf, String> {
        let safe = sanitize_label_part(window_id);
        if safe.is_empty() || safe != window_id {
            return Err(format!("invalid window id '{window_id}'"));
        }
        Ok(self.dir.join(format!("{safe}.owner.lock")))
    }

    /// One Tauri label is one live document. A reload keeps the label and gets a new window id,
    /// so the previous id's lock must be released or it looks alive until process exit.
    fn remember_label(&self, label: &str, window_id: &str) {
        let previous = {
            let Ok(mut labels) = self.labels.lock() else {
                return;
            };
            let previous = labels.get(label).filter(|id| *id != window_id).cloned();
            labels.insert(label.to_string(), window_id.to_string());
            previous
        };
        if let Some(previous) = previous {
            self.unregister_id(&previous);
        }
    }

    /// Idempotent for this process. A second call must not block: the Tauri command runs on the main thread.
    /// The held-map check and `try_lock` share one mutex so two callers cannot each open a new lock.
    fn register(&self, window_id: &str, label: &str) -> Result<(), String> {
        let mut held = self
            .held
            .lock()
            .map_err(|_| "window owner registry lock poisoned".to_string())?;
        if held.contains_key(window_id) {
            drop(held);
            self.remember_label(label, window_id);
            return Ok(());
        }
        let path = self.lock_path(window_id)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!("failed to create owner lock dir {}: {e}", parent.display())
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("failed to open owner lock {}: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                held.insert(window_id.to_string(), file);
                drop(held);
                self.remember_label(label, window_id);
                Ok(())
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "owner lock for '{window_id}' is held by another process"
            )),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(format!("failed to lock owner {}: {e}", path.display()))
            }
        }
    }

    fn unregister_id(&self, window_id: &str) {
        if let Ok(mut held) = self.held.lock() {
            held.remove(window_id);
        }
        if let Ok(mut labels) = self.labels.lock() {
            labels.retain(|_, id| id != window_id);
        }
    }

    fn unregister_label(&self, label: &str) {
        let id = self
            .labels
            .lock()
            .ok()
            .and_then(|mut labels| labels.remove(label));
        if let Some(id) = id {
            self.unregister_id(&id);
        }
    }

    /// `Ok(true)` only when this process or another process holds the owner lock.
    /// `Ok(false)` is proof that no process holds it. IO errors are not proof of death.
    fn is_alive(&self, window_id: &str) -> Result<bool, String> {
        let held = self
            .held
            .lock()
            .map_err(|_| "window owner registry lock poisoned".to_string())?;
        if held.contains_key(window_id) {
            return Ok(true);
        }
        drop(held);
        let path = self.lock_path(window_id)?;
        // Open directly. `Path::exists` is false on permission and other metadata errors, which is not owner death.
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(format!(
                    "failed to probe owner lock {}: {e}",
                    path.display()
                ))
            }
        };
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(format!(
                "failed to probe owner lock {}: {e}",
                path.display()
            )),
        }
    }
}

impl Default for DesktopWindows {
    fn default() -> Self {
        let dir = resolve_socket_from_env()
            .ok()
            .and_then(|sock| sock.parent().map(|p| p.join("desktop-window-owners")))
            .unwrap_or_else(|| std::env::temp_dir().join("om-desktop-window-owners"));
        Self::with_dir(dir)
    }
}

fn attach_desktop_window_destroy_hook(window: &tauri::WebviewWindow) {
    let app = window.app_handle().clone();
    let label = window.label().to_string();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            if let Some(windows) = app.try_state::<DesktopWindows>() {
                windows.unregister_label(&label);
            }
        }
    });
}

/// Tracks programmatic window closes so `WindowEvent::Destroyed` does not emit `om://panel-reattach` (`X1-11`).
#[derive(Default)]
pub struct ExpectedCloses(Mutex<HashSet<String>>);

impl ExpectedCloses {
    pub fn mark(&self, label: &str) {
        if let Ok(mut guard) = self.0.lock() {
            guard.insert(label.to_string());
        }
    }

    pub fn take(&self, label: &str) -> bool {
        self.0
            .lock()
            .map(|mut guard| guard.remove(label))
            .unwrap_or(false)
    }
}

/// Durable reservation record persisted before confirmed order dispatch and retained across restarts (`C1-3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderLatchRecord {
    pub request_id: String,
    pub summary: String,
    pub status: String,
    pub latched_utc: String,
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

/// Structured error distinguishing reservation conflicts from unreadable/corrupt storage (`C1-3`, `C6-1`).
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
/// durably across crashes and restarts (`C1-3`, `C6-2`, `X7-1`).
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
        let path = resolve_socket_from_env()
            .ok()
            .and_then(|sock| sock.parent().map(|p| p.join("desktop-order-latches.json")))
            .unwrap_or_else(|| std::env::temp_dir().join("om-desktop-order-latches.json"));
        Self::with_path(path)
    }
}

impl OrderReservationStore {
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
            if map.get(account_id).map(|r| r.request_id.as_str()) == Some(request_id) {
                if is_ambiguous {
                    map.insert(
                        account_id.to_string(),
                        OrderLatchRecord {
                            request_id: request_id.to_string(),
                            summary: summary.to_string(),
                            status: "unknown".to_string(),
                            latched_utc: Utc::now().to_rfc3339(),
                        },
                    );
                } else {
                    map.remove(account_id);
                }
                Self::persist(&map, path)?;
            }
            Ok(())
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
            if map.get(account_id).map(|r| r.request_id.as_str()) != Some(request_id) {
                return Ok(());
            }
            map.insert(
                account_id.to_string(),
                OrderLatchRecord {
                    request_id: request_id.to_string(),
                    summary: summary.to_string(),
                    status: "unknown".to_string(),
                    latched_utc: Utc::now().to_rfc3339(),
                },
            );
            Self::persist(&map, path)
        });
    }

    /// Manually clears an abandoned or `unknown` reservation ONLY if no live dispatch owns the
    /// account AND the stored `request_id` matches (`X7-1`). Zero wall-clock heuristics.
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
            let map = Self::read_map(path)?;
            let Some(mut rec) = map.get(account_id).cloned() else {
                return Ok(None);
            };
            if rec.status == "in_flight" && !self.is_dispatch_live(account_id)? {
                rec.status = "abandoned".to_string();
            }
            Ok(Some(rec))
        })
        .map_err(|e| e.message().to_string())
    }
}

/// Returns the durable native order reservation/latch for `account_id`, if any (`C1-3`).
#[tauri::command]
fn get_order_latch(app: AppHandle, account_id: String) -> Result<Option<OrderLatchRecord>, String> {
    app.state::<OrderReservationStore>().get(&account_id)
}

/// Manually clears an abandoned/unknown native order reservation only when no live dispatch owns
/// it AND `request_id` matches (`C1-3`, `X7-1`).
#[tauri::command]
fn clear_order_latch(
    app: AppHandle,
    account_id: String,
    request_id: String,
) -> Result<ManualClearOutcome, String> {
    app.state::<OrderReservationStore>()
        .manual_clear(&account_id, &request_id)
}

/// Holds this document's cross-process owner lock. Confirm must wait until this succeeds.
#[tauri::command]
fn register_desktop_window(app: AppHandle, window_id: String, label: String) -> Result<(), String> {
    app.state::<DesktopWindows>().register(&window_id, &label)
}

/// Releases this document's owner lock. A reload issues a new id; the old owner is then gone.
#[tauri::command]
fn unregister_desktop_window(app: AppHandle, window_id: String) {
    app.state::<DesktopWindows>().unregister_id(&window_id);
}

/// `Ok(false)` means no process holds the owner lock. Errors are not proof the owner is gone.
#[tauri::command]
fn desktop_window_alive(app: AppHandle, window_id: String) -> Result<bool, String> {
    app.state::<DesktopWindows>().is_alive(&window_id)
}

/// Sends an `IpcCommand` to `om-core` on a blocking thread so the UI never stalls.
#[tauri::command]
async fn ipc_call(app: AppHandle, command: IpcCommand) -> IpcResponse {
    let store = app.state::<OrderReservationStore>();
    let may_change_orders = command.may_change_orders();
    let is_halt = matches!(command, IpcCommand::RiskHalt { .. });
    let reservation = match &command {
        IpcCommand::OrderPlace(p) if p.confirm => Some((
            p.account_id.clone(),
            p.request_id.clone().unwrap_or_default(),
            format!(
                "{:?} {} {:?}:{}",
                p.side, p.quantity, p.exchange, p.tradingsymbol
            ),
        )),
        _ => None,
    };
    let mut lease: Option<(String, String, String, std::fs::File)> = None;
    if let Some((ref acct, ref req_id, ref summary)) = reservation {
        let record = OrderLatchRecord {
            request_id: req_id.clone(),
            summary: summary.clone(),
            status: "in_flight".to_string(),
            latched_utc: Utc::now().to_rfc3339(),
        };
        match store.try_acquire(acct, record) {
            Ok(file) => lease = Some((acct.clone(), req_id.clone(), summary.clone(), file)),
            Err(err) => {
                let (exit_code, code) = match err {
                    LatchStoreError::Conflict(_) => {
                        (exit_codes::BLOCKED, "ORDER_DISPATCH_IN_FLIGHT")
                    }
                    LatchStoreError::Storage(_) => {
                        (exit_codes::INFRA_ERROR, "ORDER_LATCH_STORE_ERROR")
                    }
                };
                return IpcResponse::err(
                    Uuid::new_v4().to_string(),
                    exit_code,
                    code,
                    err.message().to_string(),
                    None,
                );
            }
        }
    }
    let socket = match resolve_socket_from_env() {
        Ok(path) => path,
        Err(msg) => {
            if let Some((acct, req_id, summary, file)) = lease {
                store.finish_dispatch(&acct, &req_id, &summary, false, file);
            }
            return IpcResponse::err(
                Uuid::new_v4().to_string(),
                exit_codes::INVALID_INPUT,
                "INVALID_OM_ENV",
                msg,
                None,
            );
        }
    };
    let result = tauri::async_runtime::spawn_blocking(move || {
        send_command_to_daemon(&socket, command, DEFAULT_IPC_TIMEOUT)
    })
    .await;
    if let Some((acct, req_id, summary, file)) = lease {
        let is_ambiguous = match &result {
            Ok(resp) => resp.exit_code == exit_codes::UNKNOWN_ORDER,
            Err(_) => true,
        };
        store.finish_dispatch(&acct, &req_id, &summary, is_ambiguous, file);
    }
    match result {
        Ok(resp) => resp,
        Err(e) if may_change_orders => IpcResponse::err(
            Uuid::new_v4().to_string(),
            exit_codes::UNKNOWN_ORDER,
            if is_halt {
                "HALT_OUTCOME_UNKNOWN"
            } else {
                "UNKNOWN_ORDER_STATE"
            },
            if is_halt {
                format!("IPC task interrupted after dispatch ({e}) — HALT outcome is unconfirmed — check Risk Status and press HALT again if needed.")
            } else {
                format!("IPC task interrupted after dispatch ({e}) — DO NOT resend. Check Orders or Reconcile.")
            },
            None,
        ),
        Err(e) => IpcResponse::err(
            Uuid::new_v4().to_string(),
            exit_codes::INFRA_ERROR,
            "IPC_TASK_FAILED",
            e.to_string(),
            None,
        ),
    }
}

/// Returns non-secret runtime environment info (`account_id`, `is_demo`, `socket_path`).
#[tauri::command]
fn get_runtime_env() -> RuntimeEnvInfo {
    resolve_runtime_env(location::environment)
}

/// RFC 3986 percent-encoding for query parameter values so symbols like `M&M`, `J&KBANK`, or
/// index names containing spaces (`NIFTY 50`) round-trip without truncation (`C2-3`, `X1-11`).
pub fn encode_query_component(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("query parameter must not contain control characters".into());
    }
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    Ok(out)
}

/// Builds a popout URL with percent-encoded panel, link group, exchange, symbol, layout ID, and slot ID.
pub fn build_popout_url(
    panel_id: &str,
    link_group: &str,
    exchange: Option<&str>,
    symbol: Option<&str>,
    layout_id: Option<&str>,
    slot_id: Option<&str>,
) -> Result<String, String> {
    let mut url = format!(
        "index.html?popout={}&link={}",
        encode_query_component(panel_id)?,
        encode_query_component(link_group)?
    );
    if let (Some(ex), Some(sym)) = (exchange, symbol) {
        if !ex.trim().is_empty() && !sym.trim().is_empty() {
            url.push_str(&format!(
                "&ex={}&sym={}",
                encode_query_component(ex.trim())?,
                encode_query_component(sym.trim())?
            ));
        }
    }
    if let Some(lid) = layout_id {
        if !lid.trim().is_empty() {
            url.push_str(&format!("&layout={}", encode_query_component(lid.trim())?));
        }
    }
    if let Some(sid) = slot_id {
        if !sid.trim().is_empty() {
            url.push_str(&format!("&slot={}", encode_query_component(sid.trim())?));
        }
    }
    Ok(url)
}

fn sanitize_label_part(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// Computes a deterministic window label scoped by `(layout_id, slot_id)` so two layouts
/// sharing a slot ID never collide, and standalone order tickets reuse one window (`X1-11`, `X1-14`).
pub fn resolve_panel_window_label(
    panel_id: &str,
    layout_id: Option<&str>,
    slot_id: Option<&str>,
    seq: u64,
) -> Result<String, String> {
    if let Some(s) = slot_id {
        let safe_slot = sanitize_label_part(s);
        if safe_slot.is_empty() {
            return Err("invalid slot_id".into());
        }
        if let Some(lid) = layout_id {
            let safe_layout = sanitize_label_part(lid);
            if safe_layout.is_empty() {
                return Err("invalid layout_id".into());
            }
            return Ok(format!("panel-l-{safe_layout}-s-{safe_slot}"));
        }
        return Ok(format!("panel-slot-{safe_slot}"));
    }
    let safe_label_part = sanitize_label_part(panel_id);
    if safe_label_part.is_empty() {
        return Err("invalid panel_id".into());
    }
    if panel_id == "order_ticket" {
        return Ok("panel-order_ticket".to_string());
    }
    Ok(format!("panel-{safe_label_part}-{seq}"))
}

/// Opens a secondary multi-monitor window for any panel (`WSP-1`), forwarding its encoded symbol
/// and optionally restoring/tracking layout-scoped detached slot bounds (`X1-11`, `X1-14`).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn open_panel_window(
    app: AppHandle,
    panel_id: String,
    title: String,
    link_group: String,
    exchange: Option<String>,
    symbol: Option<String>,
    layout_id: Option<String>,
    slot_id: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<String, String> {
    let seq = WINDOW_SEQ.fetch_add(1, Ordering::Relaxed);
    let label =
        resolve_panel_window_label(&panel_id, layout_id.as_deref(), slot_id.as_deref(), seq)?;
    let url = build_popout_url(
        &panel_id,
        &link_group,
        exchange.as_deref(),
        symbol.as_deref(),
        layout_id.as_deref(),
        slot_id.as_deref(),
    )?;

    if let Some(existing) = app.get_webview_window(&label) {
        if let (Some(w), Some(h)) = (width, height) {
            if w.is_finite() && h.is_finite() {
                let _ = existing.set_size(tauri::LogicalSize::new(w.max(420.0), h.max(320.0)));
            }
        }
        if let (Some(px), Some(py)) = (x, y) {
            if px.is_finite() && py.is_finite() {
                let _ = existing.set_position(tauri::LogicalPosition::new(px, py));
            }
        }
        let _ = existing.set_focus();
        return Ok(label);
    }

    let mut builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App(url.into()))
        .title(title)
        .inner_size(
            width.unwrap_or(760.0).max(420.0),
            height.unwrap_or(580.0).max(320.0),
        )
        .min_inner_size(420.0, 320.0);
    if let (Some(px), Some(py)) = (x, y) {
        if px.is_finite() && py.is_finite() {
            builder = builder.position(px, py);
        }
    }
    let window = builder
        .build()
        .map_err(|e| format!("failed to open popout window: {e}"))?;
    attach_desktop_window_destroy_hook(&window);

    if let Some(sid) = slot_id {
        let app_handle = app.clone();
        let win_handle = window.clone();
        let lid = layout_id;
        let label_clone = label.clone();
        window.on_window_event(move |event| match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                let scale = win_handle.scale_factor().unwrap_or(1.0).max(0.5);
                if let (Ok(pos), Ok(size)) = (win_handle.outer_position(), win_handle.inner_size())
                {
                    let _ = app_handle.emit(
                        "om://panel-bounds",
                        serde_json::json!({
                            "layoutId": lid,
                            "slotId": sid,
                            "x": (pos.x as f64) / scale,
                            "y": (pos.y as f64) / scale,
                            "width": (size.width as f64) / scale,
                            "height": (size.height as f64) / scale,
                        }),
                    );
                }
            }
            tauri::WindowEvent::Destroyed => {
                // Skip reattach emit on programmatic closes (e.g., layout switches) (`X1-11`).
                if app_handle.state::<ExpectedCloses>().take(&label_clone) {
                    return;
                }
                let _ = app_handle.emit(
                    "om://panel-reattach",
                    serde_json::json!({ "layoutId": lid, "slotId": sid }),
                );
            }
            _ => {}
        });
    }
    Ok(label)
}

/// Closes a detached panel popout window by `(layout_id, slot_id)` when re-attaching or switching layouts (`X1-11`).
#[tauri::command]
async fn close_panel_window(
    app: AppHandle,
    slot_id: String,
    layout_id: Option<String>,
) -> Result<(), String> {
    let label = resolve_panel_window_label("watchlist", layout_id.as_deref(), Some(&slot_id), 0)?;
    if let Some(window) = app.get_webview_window(&label) {
        app.state::<ExpectedCloses>().mark(&label);
        let _ = window.close();
    }
    Ok(())
}

/// Registers (or atomically replaces) the OS-wide global Halt shortcut (`STP-3`, `C1-9`, `X1-6`).
/// Registers the new shortcut BEFORE removing the old one so a failed rebind never disarms Halt.
#[tauri::command]
fn register_halt_shortcut(
    app: AppHandle,
    state: State<'_, HaltShortcutState>,
    accelerator: String,
    mode: TradingMode,
) -> Result<(), String> {
    let shortcut: Shortcut = accelerator
        .parse()
        .map_err(|e| format!("invalid shortcut '{accelerator}': {e}"))?;

    let mut guard = state
        .0
        .lock()
        .map_err(|_| "halt shortcut state lock poisoned".to_string())?;
    if *guard == Some(shortcut) {
        return Ok(());
    }

    let env = resolve_runtime_env(location::environment);
    if let Some(err) = env.config_error {
        return Err(format!("invalid OM runtime environment: {err}"));
    }
    let validated_account = env.account_id;
    let app_handle = app.clone();
    app.global_shortcut()
        .on_shortcut(shortcut, move |_app, _shortcut, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }
            let acct = validated_account.clone();
            let handle = app_handle.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let resp = match resolve_socket_from_env() {
                    Ok(socket) => send_command_to_daemon(
                        &socket,
                        IpcCommand::RiskHalt {
                            account_id: acct,
                            mode,
                            note: Some("global halt shortcut".into()),
                        },
                        DEFAULT_IPC_TIMEOUT,
                    ),
                    Err(msg) => IpcResponse::err(
                        Uuid::new_v4().to_string(),
                        exit_codes::INVALID_INPUT,
                        "INVALID_OM_ENV",
                        msg,
                        None,
                    ),
                };
                let _ = handle.emit("om://global-halt", resp);
            });
        })
        .map_err(|e| format!("failed to register global Halt shortcut '{accelerator}': {e}"))?;

    if let Some(prev) = guard.replace(shortcut) {
        let _ = app.global_shortcut().unregister(prev);
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(HaltShortcutState::default())
        .manage(ExpectedCloses::default())
        .manage(DesktopWindows::default())
        .manage(OrderReservationStore::default())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                attach_desktop_window_destroy_hook(&window);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            ipc_call,
            get_runtime_env,
            open_panel_window,
            close_panel_window,
            register_halt_shortcut,
            get_order_latch,
            clear_order_latch,
            register_desktop_window,
            unregister_desktop_window,
            desktop_window_alive,
        ])
        .run(tauri::generate_context!())
        .expect("error while running OM Terminal");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_window_owner_lock_is_visible_to_another_instance_until_released() {
        let dir = std::env::temp_dir().join(format!("om-window-owners-{}", Uuid::new_v4()));
        let owner = DesktopWindows::with_dir(dir.clone());
        let other = DesktopWindows::with_dir(dir.clone());
        assert!(!other.is_alive("win-a").unwrap());
        owner.register("win-a", "main").unwrap();
        owner.register("win-a", "main").unwrap();
        assert!(owner.is_alive("win-a").unwrap());
        assert!(
            other.is_alive("win-a").unwrap(),
            "another instance must see the OS owner lock"
        );
        let blocked = other.register("win-a", "other").unwrap_err();
        assert!(
            blocked.contains("held by another process"),
            "another instance must not block on the owner lock, got {blocked}"
        );
        owner.unregister_id("win-a");
        assert!(!other.is_alive("win-a").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_lock_probe_failure_is_not_treated_as_owner_death() {
        let dir = std::env::temp_dir().join(format!("om-window-owners-probe-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let not_a_dir = dir.join("not-a-dir");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let windows = DesktopWindows::with_dir(not_a_dir);
        let probed = windows.is_alive("win-a");
        assert!(
            probed.is_err(),
            "a probe that cannot see the lock must not report the owner dead, got {probed:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_label_registration_releases_the_previous_window() {
        let dir = std::env::temp_dir().join(format!("om-window-owners-label-{}", Uuid::new_v4()));
        let windows = DesktopWindows::with_dir(dir.clone());
        let other = DesktopWindows::with_dir(dir.clone());
        windows.register("win-old", "main").unwrap();
        windows.register("win-new", "main").unwrap();
        assert!(
            !windows.is_alive("win-old").unwrap(),
            "the previous document for this label must drop its lock"
        );
        assert!(windows.is_alive("win-new").unwrap());
        assert!(!other.is_alive("win-old").unwrap());
        assert!(other.is_alive("win-new").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn popout_url_percent_encodes_ampersand_and_space_symbols_without_truncation() {
        let mm =
            build_popout_url("order_ticket", "A", Some("NSE"), Some("M&M"), None, None).unwrap();
        assert_eq!(mm, "index.html?popout=order_ticket&link=A&ex=NSE&sym=M%26M");

        let nifty = build_popout_url(
            "depth",
            "B",
            Some("NSE"),
            Some("NIFTY 50"),
            Some("custom-1"),
            Some("p-depth"),
        )
        .unwrap();
        assert_eq!(
            nifty,
            "index.html?popout=depth&link=B&ex=NSE&sym=NIFTY%2050&layout=custom-1&slot=p-depth"
        );

        assert!(build_popout_url("depth", "A", Some("NSE"), Some("BAD\nSYM"), None, None).is_err());
    }

    #[test]
    fn panel_window_labels_are_deterministic_for_slots_and_order_ticket() {
        assert_eq!(
            resolve_panel_window_label("watchlist", Some("custom-1"), Some("p-wl"), 7).unwrap(),
            "panel-l-custom-1-s-p-wl"
        );
        assert_ne!(
            resolve_panel_window_label("watchlist", Some("custom-1"), Some("p-wl"), 7).unwrap(),
            resolve_panel_window_label("watchlist", Some("custom-2"), Some("p-wl"), 7).unwrap()
        );
        assert_eq!(
            resolve_panel_window_label("watchlist", None, Some("p-wl"), 7).unwrap(),
            "panel-slot-p-wl"
        );
        assert_eq!(
            resolve_panel_window_label("order_ticket", None, None, 9).unwrap(),
            "panel-order_ticket"
        );
        assert_eq!(
            resolve_panel_window_label("depth", None, None, 12).unwrap(),
            "panel-depth-12"
        );
        assert!(resolve_panel_window_label("watchlist", None, Some("!!!"), 1).is_err());
    }

    #[test]
    fn order_reservation_store_persists_atomically_blocks_second_window_and_survives_restart() {
        let dir = std::env::temp_dir().join(format!("om-latch-test-{}", Uuid::new_v4()));
        let path = dir.join("latches.json");
        let rec_a = OrderLatchRecord {
            request_id: "req-A".into(),
            summary: "Buy 1 NSE:INFY".into(),
            status: "in_flight".into(),
            latched_utc: Utc::now().to_rfc3339(),
        };
        let rec_b = OrderLatchRecord {
            request_id: "req-B".into(),
            summary: "Sell 1 NSE:TCS".into(),
            status: "in_flight".into(),
            latched_utc: Utc::now().to_rfc3339(),
        };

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
        // While dispatch lease is live, manual_clear refuses the owning request (`X7-1`)!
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

    #[test]
    fn expected_closes_suppresses_programmatic_close_only_once() {
        let closes = ExpectedCloses::default();
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
        closes.mark("panel-l-intraday-s-p-depth");
        assert!(closes.take("panel-l-intraday-s-p-depth"));
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
    }
}
