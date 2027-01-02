//! Tauri v2 shell entry point for the OM Desktop Terminal (`ADR-03`, `ADR-06`, `ADR-28`).

pub mod ipc_bridge;
mod reservation;
mod windows;

use reservation::{clear_order_latch, get_order_latch};
pub use reservation::{
    LatchStoreError, ManualClearOutcome, OrderLatchRecord, OrderReservationStore,
};

use windows::{
    attach_desktop_window_destroy_hook, desktop_window_alive, register_desktop_window,
    unregister_desktop_window, DesktopWindows,
};

use chrono::Utc;
use ipc_bridge::{
    resolve_runtime_env, resolve_socket_from_env, send_command_to_daemon, RuntimeEnvInfo,
    DEFAULT_IPC_TIMEOUT,
};
use om_domain::TradingMode;
use om_ipc::{exit_codes, location, IpcCommand, IpcResponse};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use uuid::Uuid;

static WINDOW_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct HaltShortcutState(Mutex<Option<Shortcut>>);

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
    fn expected_closes_suppresses_programmatic_close_only_once() {
        let closes = ExpectedCloses::default();
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
        closes.mark("panel-l-intraday-s-p-depth");
        assert!(closes.take("panel-l-intraday-s-p-depth"));
        assert!(!closes.take("panel-l-intraday-s-p-depth"));
    }
}
