//! Printing replies: data on stdout, everything else on stderr (`CLI-4`).

use om_ipc::IpcResponse;
use std::io::Write;

pub(crate) fn emit_client_error<W1: Write, W2: Write>(
    json: bool,
    exit_code: u8,
    code: &str,
    message: &str,
    detail: Option<serde_json::Value>,
    stdout: &mut W1,
    stderr: &mut W2,
) {
    if json {
        let resp = IpcResponse::err("client", exit_code, code, message, detail);
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string())
        );
    }
    let _ = writeln!(stderr, "error [{code}]: {message}");
}

pub(crate) fn render_response<W1: Write, W2: Write>(
    resp: &IpcResponse,
    json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) {
    if json {
        // Strict CLI-4: versioned JSON on stdout, diagnostics on stderr.
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string(resp).unwrap_or_else(|_| "{}".to_string())
        );
        if let Some(ref err) = resp.error {
            let _ = writeln!(stderr, "error [{}]: {}", err.code, err.message);
        }
        return;
    }

    if resp.ok {
        if let Some(ref data) = resp.data {
            if data.get("preview").and_then(|v| v.as_bool()) == Some(true) {
                let _ = writeln!(
                    stderr,
                    "PREVIEW ONLY (no order sent; pass --confirm to execute)"
                );
            }
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
            );
        }
    } else if let Some(ref err) = resp.error {
        let _ = writeln!(
            stderr,
            "error [{}] (exit {}): {}",
            err.code, err.exit_code, err.message
        );
        if let Some(ref detail) = err.detail {
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(detail).unwrap_or_else(|_| detail.to_string())
            );
        }
    }
}
