//! Thin IPC bridge between the Tauri v2 desktop shell and `om-core` (`ADR-03`, `ADR-28`).
//!
//! Security & safety guarantees:
//! - Resolves socket & account via `om_ipc::location` (honoring `OM_DEMO=1`, `OM_HOME`, `OM_SOCKET`).
//! - Zero broker credentials, tokens, Keychain calls, or direct broker traffic.
//! - Maps `AmbiguousAfterSend` on mutating orders to `exit_codes::UNKNOWN_ORDER` (`7`) with an
//!   explicit instruction NOT to resend (`ACT-1`, `CLI-5`).

use om_ipc::location;
use om_ipc::{
    exit_codes, send_ipc_request_typed, IpcCommand, IpcRequest, IpcResponse, IpcTransportError,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default IPC request timeout for interactive desktop calls.
pub const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Non-secret runtime metadata exposed to the desktop UI (`ACC-6`, `CLI-7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeEnvInfo {
    pub account_id: String,
    pub is_demo: bool,
    pub socket_path: String,
    pub config_error: Option<String>,
}

/// Resolves runtime environment using an injectable variable lookup (testable without global env mutation).
pub fn resolve_runtime_env(variable: impl Fn(&str) -> Option<String>) -> RuntimeEnvInfo {
    let is_demo = location::is_demo(&variable);
    let account_id = variable("OM_ACCOUNT_ID").unwrap_or_else(|| "PAPER-DEFAULT".to_string());
    match location::socket(&variable, None) {
        Ok(path) => RuntimeEnvInfo {
            account_id,
            is_demo,
            socket_path: path.display().to_string(),
            config_error: None,
        },
        Err(err) => RuntimeEnvInfo {
            account_id,
            is_demo,
            socket_path: String::new(),
            config_error: Some(err),
        },
    }
}

/// Resolves the socket path from the real process environment.
pub fn resolve_socket_from_env() -> Result<PathBuf, String> {
    location::socket(location::environment, None)
}

/// Maps a typed transport error into a deterministic `CLI-5` `IpcResponse` envelope.
/// Matches `tt`'s invariant (`C1-1`, `X1-1`): ANY error after delivery (including malformed JSON)
/// returns `exit_codes::UNKNOWN_ORDER` (`7`) when `may_change_orders` is true.
/// Uses command-specific wording so an unconfirmed Halt is never discouraged from retrying (`C2-4`).
pub fn map_transport_error(
    request_id: String,
    may_change_orders: bool,
    is_halt: bool,
    err: IpcTransportError,
) -> IpcResponse {
    let was_delivered = !matches!(err, IpcTransportError::BeforeSend(_));
    if was_delivered && may_change_orders {
        let guidance = if is_halt {
            "HALT outcome is unconfirmed — check Risk Status and press HALT again if needed."
        } else {
            "DO NOT resend this order. Open Orders or run Reconcile to check the outcome first."
        };
        return IpcResponse::err(
            request_id,
            exit_codes::UNKNOWN_ORDER,
            if is_halt {
                "HALT_OUTCOME_UNKNOWN"
            } else {
                "UNKNOWN_ORDER_STATE"
            },
            format!("{err} — {guidance}"),
            None,
        );
    }
    match err {
        IpcTransportError::AmbiguousAfterSend(msg) => IpcResponse::err(
            request_id,
            exit_codes::INFRA_ERROR,
            "IPC_REPLY_LOST",
            msg,
            None,
        ),
        IpcTransportError::BeforeSend(msg) => IpcResponse::err(
            request_id,
            exit_codes::INFRA_ERROR,
            "DAEMON_UNAVAILABLE",
            msg,
            None,
        ),
        IpcTransportError::MalformedResponse(msg) => IpcResponse::err(
            request_id,
            exit_codes::INFRA_ERROR,
            "MALFORMED_IPC_RESPONSE",
            msg,
            None,
        ),
    }
}

/// Sends one `IpcCommand` synchronously to `om-core` over the local Unix domain socket.
/// Always invoke from a blocking thread (`spawn_blocking`), never on a UI/async worker.
pub fn send_command_to_daemon(
    socket_path: &Path,
    command: IpcCommand,
    timeout: Duration,
) -> IpcResponse {
    let may_change_orders = command.may_change_orders();
    let is_halt = matches!(command, IpcCommand::RiskHalt { .. });
    let request = IpcRequest::new(command);
    let req_id = request.id.clone();
    match send_ipc_request_typed(socket_path, &request, timeout) {
        Ok(resp) => resp,
        Err(err) => map_transport_error(req_id, may_change_orders, is_halt, err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::{Exchange, OrderRole, OrderType, Product, Side, TradingMode, Validity};
    use om_ipc::PlaceOrderParams;

    fn sample_confirmed_place() -> IpcCommand {
        IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
            account_id: "PAPER-DEFAULT".into(),
            mode: TradingMode::Paper,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 1,
            price: None,
            trigger_price: None,
            planned_stop_price: None,
            market_protection: None,
            role: OrderRole::Entry,
            request_id: Some("req-1".into()),
            confirm: true,
            confirm_warnings: false,
            override_note: None,
        }))
    }

    #[test]
    fn ambiguous_after_send_maps_to_exit_7_for_mutating_orders_and_exit_6_for_reads() {
        let place = sample_confirmed_place();
        assert!(place.may_change_orders());
        let resp = map_transport_error(
            "id-1".into(),
            place.may_change_orders(),
            false,
            IpcTransportError::AmbiguousAfterSend("timed out waiting for reply".into()),
        );
        assert!(!resp.ok);
        assert_eq!(resp.exit_code, exit_codes::UNKNOWN_ORDER);
        assert!(resp.error.unwrap().message.contains("DO NOT resend"));

        let halt_resp = map_transport_error(
            "id-halt".into(),
            true,
            true,
            IpcTransportError::AmbiguousAfterSend("timed out".into()),
        );
        assert_eq!(halt_resp.exit_code, exit_codes::UNKNOWN_ORDER);
        let halt_msg = halt_resp.error.unwrap().message;
        assert!(halt_msg.contains("press HALT again"));
        assert!(!halt_msg.contains("DO NOT resend"));

        let read_resp = map_transport_error(
            "id-2".into(),
            IpcCommand::Ping.may_change_orders(),
            false,
            IpcTransportError::AmbiguousAfterSend("timed out".into()),
        );
        assert!(!read_resp.ok);
        assert_eq!(read_resp.exit_code, exit_codes::INFRA_ERROR);

        // MalformedResponse arrives AFTER om-core received the request -> exit 7 for mutating orders!
        let malformed_order = map_transport_error(
            "id-3".into(),
            sample_confirmed_place().may_change_orders(),
            false,
            IpcTransportError::MalformedResponse("truncated json".into()),
        );
        assert!(!malformed_order.ok);
        assert_eq!(malformed_order.exit_code, exit_codes::UNKNOWN_ORDER);
        assert!(malformed_order
            .error
            .unwrap()
            .message
            .contains("DO NOT resend"));

        let malformed_read = map_transport_error(
            "id-4".into(),
            IpcCommand::Ping.may_change_orders(),
            false,
            IpcTransportError::MalformedResponse("truncated json".into()),
        );
        assert!(!malformed_read.ok);
        assert_eq!(malformed_read.exit_code, exit_codes::INFRA_ERROR);
    }

    #[test]
    fn socket_returning_malformed_json_maps_mutating_order_to_exit_7() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        // macOS `sockaddr_un.sun_path` is 104 bytes including the NUL. `$TMPDIR`
        // (`/var/folders/.../T`) plus a UUID directory is longer than that, so this
        // safety test would fail before it could prove a garbled order reply is exit 7.
        let dir = std::path::PathBuf::from(format!(
            "/tmp/om-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        assert!(
            sock.as_os_str().len() < 104,
            "socket path must be shorter than SUN_LEN, got {}",
            sock.display()
        );
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req = String::new();
            let _ = reader.read_line(&mut req);
            let mut writer = stream;
            let _ = writer.write_all(b"{garbled json\n");
            let _ = writer.flush();
        });
        let resp = send_command_to_daemon(&sock, sample_confirmed_place(), Duration::from_secs(2));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!resp.ok);
        assert_eq!(resp.exit_code, exit_codes::UNKNOWN_ORDER);
    }

    #[test]
    fn frontend_json_wire_contract_deserializes_into_ipc_command() {
        let payloads = [
            serde_json::json!({
                "op": "order_place",
                "account_id": "PAPER-DEFAULT",
                "mode": "Paper",
                "exchange": "NSE",
                "tradingsymbol": "INFY",
                "side": "Buy",
                "product": "CNC",
                "order_type": "Market",
                "validity": "Ioc",
                "quantity": 10,
                "price": null,
                "trigger_price": null,
                "planned_stop_price": null,
                "market_protection": "Auto",
                "role": "Entry",
                "request_id": "req-1",
                "confirm": false,
                "confirm_warnings": false,
                "override_note": null
            }),
            serde_json::json!({
                "op": "order_place",
                "account_id": "PAPER-DEFAULT",
                "mode": "Paper",
                "exchange": "NFO",
                "tradingsymbol": "NIFTY27JAN25000CE",
                "side": "Sell",
                "product": "NRML",
                "order_type": "StopLossMarket",
                "validity": { "TtlMinutes": 5 },
                "quantity": 65,
                "price": null,
                "trigger_price": "120.50",
                "planned_stop_price": null,
                "market_protection": { "Percent": "1.5" },
                "role": "Entry",
                "request_id": "req-2",
                "confirm": true,
                "confirm_warnings": false,
                "override_note": null
            }),
            serde_json::json!({
                "op": "quotes_batch",
                "instruments": [["NSE", "INFY"], ["NSE", "TCS"]],
                "include_depth": false
            }),
            serde_json::json!({
                "op": "instruments_search",
                "query": "NIFTY",
                "exchange": "NFO",
                "instrument_type": "CE",
                "expiry": "2027-01-28",
                "strike": "25000",
                "limit": 25
            }),
            serde_json::json!({
                "op": "history_candles",
                "instrument_token": 408065,
                "interval": "Minute1",
                "from_utc": "2027-01-01T04:00:00Z",
                "to_utc": "2027-01-01T05:00:00Z",
                "limit": 50,
                "include_incomplete": true
            }),
        ];
        for (idx, p) in payloads.iter().enumerate() {
            serde_json::from_value::<IpcCommand>(p.clone())
                .unwrap_or_else(|e| panic!("frontend payload #{idx} failed to deserialize: {e}"));
        }
    }

    #[test]
    fn demo_env_resolves_isolated_socket_and_rejects_om_home() {
        let demo = resolve_runtime_env(|k| match k {
            "OM_DEMO" => Some("1".into()),
            "HOME" => Some("/Users/test".into()),
            _ => None,
        });
        assert!(demo.is_demo);
        assert_eq!(demo.account_id, "PAPER-DEFAULT");
        assert_eq!(demo.socket_path, "/Users/test/.om-demo/core.sock");
        assert!(demo.config_error.is_none());

        let conflict = resolve_runtime_env(|k| match k {
            "OM_DEMO" => Some("1".into()),
            "OM_HOME" => Some("/Users/test/.om".into()),
            "HOME" => Some("/Users/test".into()),
            _ => None,
        });
        assert!(conflict.config_error.is_some());
        assert!(conflict.socket_path.is_empty());
    }
}
