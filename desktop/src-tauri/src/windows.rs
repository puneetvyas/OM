//! Cross-process proof that a desktop document is still open.

use crate::ipc_bridge::resolve_socket_from_env;
use crate::sanitize_label_part;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

/// Cross-process proof that a desktop document is still open.
/// Each registered window holds an OS file lock until it unregisters or the process exits.
/// Another process observes that lock with `try_lock`; a missing holder is the only proof the owner is gone.
pub(crate) struct DesktopWindows {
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

pub(crate) fn attach_desktop_window_destroy_hook(window: &tauri::WebviewWindow) {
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

/// Holds this document's cross-process owner lock. Confirm must wait until this succeeds.
#[tauri::command]
pub(crate) fn register_desktop_window(
    app: AppHandle,
    window_id: String,
    label: String,
) -> Result<(), String> {
    app.state::<DesktopWindows>().register(&window_id, &label)
}

/// Releases this document's owner lock. A reload issues a new id; the old owner is then gone.
#[tauri::command]
pub(crate) fn unregister_desktop_window(app: AppHandle, window_id: String) {
    app.state::<DesktopWindows>().unregister_id(&window_id);
}

/// `Ok(false)` means no process holds the owner lock. Errors are not proof the owner is gone.
#[tauri::command]
pub(crate) fn desktop_window_alive(app: AppHandle, window_id: String) -> Result<bool, String> {
    app.state::<DesktopWindows>().is_alive(&window_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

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
}
