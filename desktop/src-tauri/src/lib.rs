//! Tauri v2 shell entry point for the OM Desktop Terminal (`ADR-03`, `ADR-06`, `ADR-28`).

pub mod ipc_bridge;
mod popout;
mod reservation;

pub(crate) use popout::sanitize_label_part;
pub use popout::{
    build_popout_url, encode_query_component, resolve_panel_window_label, ExpectedCloses,
};
use popout::{close_panel_window, open_panel_window};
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
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use uuid::Uuid;

#[derive(Default)]
struct HaltShortcutState(Mutex<Option<Shortcut>>);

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
