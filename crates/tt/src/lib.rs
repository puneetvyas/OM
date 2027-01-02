//! Companion CLI library (`tt`, Phase 1D-2, `CLI-1..8`).
//!
//! Talks exclusively to `om-core` over the local Unix domain socket (`~/.om/core.sock`, `0600`).
//! Never holds credentials or talks directly to a broker.
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `args` | Commands and options, as `clap` reads them |
//! | `parse` | Turning what the operator typed into OM types |
//! | `commands` | Turning a command line into a request |
//! | `render` | Printing replies |

mod args;
mod commands;
mod parse;
mod render;

pub use args::*;
pub use commands::{build_ipc_command, resolve_account_id, resolve_socket_path};
pub use parse::{parse_exchange, parse_exchange_symbol};

use clap::CommandFactory;
use clap_complete::{generate, Shell};
use commands::order_request_id;
use om_ipc::{exit_codes, send_ipc_request_typed, IpcRequest, IpcResponse, IpcTransportError};
use render::{emit_client_error, render_response};
use std::io::Write;
use std::time::Duration;

/// Runs `tt` against `stdout` / `stderr` over the real `om-core` Unix domain socket and returns
/// the deterministic `CLI-5` exit code (`0..7`).
pub fn execute_cli<W1: Write, W2: Write>(cli: Cli, stdout: &mut W1, stderr: &mut W2) -> u8 {
    let socket = cli.socket.clone();
    let timeout = Duration::from_secs(cli.timeout_secs.max(1));
    execute_cli_with_typed_sender(cli, stdout, stderr, |request| {
        let socket_path =
            resolve_socket_path(socket.clone()).map_err(IpcTransportError::BeforeSend)?;
        send_ipc_request_typed(&socket_path, request, timeout)
    })
}

/// Runs `tt` using an injected typed IPC transport function (enabling full CLI contract tests,
/// including post-send timeout exit-7 handling, without requiring OS socket privileges).
pub fn execute_cli_with_typed_sender<W1, W2, F>(
    cli: Cli,
    stdout: &mut W1,
    stderr: &mut W2,
    sender: F,
) -> u8
where
    W1: Write,
    W2: Write,
    F: FnOnce(&IpcRequest) -> Result<IpcResponse, IpcTransportError>,
{
    if let Commands::Completions { shell } = cli.command {
        let mut cmd = Cli::command();
        let target = match shell {
            ShellArg::Zsh => Shell::Zsh,
            ShellArg::Bash => Shell::Bash,
            ShellArg::Fish => Shell::Fish,
        };
        generate(target, &mut cmd, "tt", stdout);
        return exit_codes::OK;
    }

    let ipc_cmd = match build_ipc_command(&cli) {
        Ok(Some(c)) => c,
        Ok(None) => return exit_codes::OK,
        Err(msg) => {
            emit_client_error(
                cli.json,
                exit_codes::INVALID_INPUT,
                "INVALID_INPUT",
                &msg,
                None,
                stdout,
                stderr,
            );
            return exit_codes::INVALID_INPUT;
        }
    };

    let may_change_orders = ipc_cmd.may_change_orders();
    let order_request_id = order_request_id(&ipc_cmd).map(ToOwned::to_owned);
    if let (true, Some(id)) = (may_change_orders, &order_request_id) {
        let _ = writeln!(stderr, "request_id={id}");
    }

    let error = match sender(&IpcRequest::new(ipc_cmd.clone())) {
        Ok(response) => {
            render_response(&response, &ipc_cmd, cli.json, stdout, stderr);
            return response.exit_code;
        }
        Err(error) => error,
    };
    // Once the request was delivered, a missing or unreadable answer says nothing about the order.
    let was_delivered = !matches!(error, IpcTransportError::BeforeSend(_));
    let (exit_code, code, warning) = if was_delivered && may_change_orders {
        (
            exit_codes::UNKNOWN_ORDER,
            "ORDER_IPC_TIMEOUT_AMBIGUOUS",
            Some("om-core received the request but its answer was lost; it may have taken effect. Check `tt order list` and `tt risk status` before trying again, and repeat an order only with the same request_id."),
        )
    } else {
        (exit_codes::INFRA_ERROR, "IPC_UNAVAILABLE", None)
    };
    let detail = (warning.is_some() || order_request_id.is_some())
        .then(|| serde_json::json!({ "request_id": order_request_id, "warning": warning }));
    emit_client_error(
        cli.json,
        exit_code,
        code,
        &error.to_string(),
        detail,
        stdout,
        stderr,
    );
    if let Some(warning) = warning {
        let _ = writeln!(stderr, "{warning}");
    }
    exit_code
}

/// Convenience wrapper for string-error transport closures.
pub fn execute_cli_with_sender<W1, W2, F>(
    cli: Cli,
    stdout: &mut W1,
    stderr: &mut W2,
    sender: F,
) -> u8
where
    W1: Write,
    W2: Write,
    F: FnOnce(&IpcRequest) -> Result<IpcResponse, String>,
{
    execute_cli_with_typed_sender(cli, stdout, stderr, |req| {
        sender(req).map_err(IpcTransportError::BeforeSend)
    })
}
