//! Tauri v2 shell entry point for the OM Desktop Terminal (`ADR-03`, `ADR-06`, `ADR-28`).

pub mod ipc_bridge;
mod modify_reservation;
mod popout;
mod reservation;

pub(crate) use popout::sanitize_label_part;
pub use popout::{
    build_popout_url, encode_query_component, resolve_panel_window_label, ExpectedCloses,
};
use popout::{close_panel_window, open_panel_window};
mod windows;

use modify_reservation::{announce_change, list_modify_reservations, ModifyReservations};
use reservation::{clear_order_latch, get_order_latch, Dispatch};
pub use reservation::{
    LatchStoreError, ManualClearOutcome, OrderLatchRecord, OrderReservationStore,
};

use windows::{
    attach_desktop_window_destroy_hook, desktop_window_alive, register_desktop_window,
    unregister_desktop_window, DesktopWindows,
};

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

/// Takes the reservation a confirmed order needs before it is sent. An `Err` is the refusal to
/// return: nothing may be sent.
fn reserve<'s>(
    orders: &'s OrderReservationStore,
    modifies: &'s ModifyReservations,
    command: &IpcCommand,
) -> Result<Option<Dispatch<'s>>, Box<IpcResponse>> {
    match command {
        IpcCommand::OrderPlace(p) if p.confirm => {
            let summary = format!(
                "{:?} {} {:?}:{}",
                p.side, p.quantity, p.exchange, p.tradingsymbol
            );
            let request_id = p.request_id.clone().unwrap_or_default();
            let record = OrderLatchRecord::in_flight(request_id, summary, None);
            orders.begin(&p.account_id, record).map(Some).map_err(|e| {
                let (exit_code, code) = match e {
                    LatchStoreError::Conflict(_) => {
                        (exit_codes::BLOCKED, "ORDER_DISPATCH_IN_FLIGHT")
                    }
                    LatchStoreError::Storage(_) => {
                        (exit_codes::INFRA_ERROR, "ORDER_LATCH_STORE_ERROR")
                    }
                };
                let id = Uuid::new_v4().to_string();
                Box::new(IpcResponse::err(id, exit_code, code, e.message(), None))
            })
        }
        IpcCommand::OrderModify(p) if p.confirm => modifies.begin(p).map(Some),
        _ => Ok(None),
    }
}

/// Sends an `IpcCommand` to `om-core` on a blocking thread so the UI never stalls.
#[tauri::command]
async fn ipc_call(app: AppHandle, command: IpcCommand) -> IpcResponse {
    let orders = app.state::<OrderReservationStore>();
    let modifies = app.state::<ModifyReservations>();
    let may_change_orders = command.may_change_orders();
    let is_halt = matches!(command, IpcCommand::RiskHalt { .. });
    let touches_modifies = match &command {
        IpcCommand::OrderModify(p) => p.confirm,
        IpcCommand::OrderSettleModify { .. } => true,
        _ => false,
    };
    let socket = match resolve_socket_from_env() {
        Ok(path) => path,
        Err(msg) => {
            return IpcResponse::err(
                Uuid::new_v4().to_string(),
                exit_codes::INVALID_INPUT,
                "INVALID_OM_ENV",
                msg,
                None,
            );
        }
    };
    let dispatch = match reserve(&orders, &modifies, &command) {
        Ok(dispatch) => dispatch,
        Err(refusal) => return *refusal,
    };
    if touches_modifies {
        announce_change(&app);
    }
    let handle = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let send = |command| send_command_to_daemon(&socket, command, DEFAULT_IPC_TIMEOUT);
        match command {
            IpcCommand::OrderSettleModify {
                account_id,
                mode,
                internal_id,
                ..
            } => handle
                .state::<ModifyReservations>()
                .settle(account_id, mode, internal_id, send),
            command => send(command),
        }
    })
    .await;
    if let Some(dispatch) = dispatch {
        dispatch.finish(match &result {
            Ok(resp) => resp.exit_code == exit_codes::UNKNOWN_ORDER,
            Err(_) => true,
        });
    }
    if touches_modifies {
        announce_change(&app);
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

/// Registers (or atomically replaces) the OS-wide global Halt shortcut (`STP-3`).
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
        .manage(ModifyReservations::default())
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
            list_modify_reservations,
            register_desktop_window,
            unregister_desktop_window,
            desktop_window_alive,
        ])
        .run(tauri::generate_context!())
        .expect("error while running OM Terminal");
}
