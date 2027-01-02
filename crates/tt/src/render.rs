//! Printing replies: data on stdout, everything else on stderr (`CLI-4`).
//!
//! When `--json` is passed, emits the strict versioned [`IpcResponse`] envelope on `stdout`.
//! Otherwise the command selects a human view. Banners still show account, mode, halt, and lock
//! status (`ACC-6`). Each view deserializes its own reply type. A reply that does not match that
//! type is pretty-printed, with a warning on stderr. Commands without a human view, and preview
//! replies, pretty-print with no mismatch warning.

use om_ipc::replies::{
    DepthLevelReply, DoctorReply, OrderListReply, OrderRowReply, PositionsReply, QuoteReply,
    RiskStatusReply, SessionLoginReply,
};
use om_ipc::{IpcCommand, IpcResponse};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::io::Write;

pub(crate) fn emit_client_error<W1: Write, W2: Write>(
    json: bool,
    exit_code: u8,
    code: &str,
    message: &str,
    detail: Option<Value>,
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
    command: &IpcCommand,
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
        let missing = Value::Null;
        let Some(data) = resp
            .data
            .as_ref()
            .or(has_typed_view(command).then_some(&missing))
        else {
            return;
        };
        if data.get("preview").and_then(Value::as_bool) == Some(true) {
            let _ = writeln!(
                stderr,
                "PREVIEW ONLY (no order sent; pass --confirm to execute)"
            );
        }
        if !render_for_command(command, data, stdout, stderr) {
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

fn has_typed_view(command: &IpcCommand) -> bool {
    matches!(
        command,
        IpcCommand::Positions { .. }
            | IpcCommand::OrderList { .. }
            | IpcCommand::Doctor { .. }
            | IpcCommand::RiskStatus { .. }
            | IpcCommand::QuoteGet { .. }
            | IpcCommand::SessionLogin { .. }
    )
}

/// Renders the human view for `command`. Returns `false` when the caller should print JSON.
fn render_for_command<W1: Write, W2: Write>(
    command: &IpcCommand,
    data: &Value,
    stdout: &mut W1,
    stderr: &mut W2,
) -> bool {
    if data.get("preview").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match command {
        IpcCommand::Positions { .. } => {
            render_typed(data, stdout, stderr, "positions", render_positions)
        }
        IpcCommand::OrderList { .. } => render_typed(data, stdout, stderr, "orders", render_orders),
        IpcCommand::Doctor { .. } => render_typed(data, stdout, stderr, "doctor", render_doctor),
        IpcCommand::RiskStatus { .. } => {
            render_typed(data, stdout, stderr, "risk status", render_risk_status)
        }
        IpcCommand::QuoteGet { .. } => render_typed(data, stdout, stderr, "quote", render_quote),
        IpcCommand::SessionLogin { .. } => {
            render_typed(data, stdout, stderr, "session login", render_session_login)
        }
        _ => false,
    }
}

fn render_typed<T, W1, W2>(
    data: &Value,
    stdout: &mut W1,
    stderr: &mut W2,
    view: &str,
    draw: fn(&T, &mut W1),
) -> bool
where
    T: DeserializeOwned,
    W1: Write,
    W2: Write,
{
    match T::deserialize(data) {
        Ok(typed) => {
            draw(&typed, stdout);
            true
        }
        Err(_) => {
            let _ = writeln!(stderr, "warning: reply did not match the {view} view");
            false
        }
    }
}

fn render_positions<W: Write>(view: &PositionsReply, out: &mut W) {
    let _ = writeln!(
        out,
        "Positions · {} [{:?}] ({} net)",
        view.account_id,
        view.mode,
        view.net.len()
    );
    if view.unsupported_count > 0 {
        let _ = writeln!(
            out,
            "  WARNING: {} unsupported broker position row(s) omitted; position view is INCOMPLETE",
            view.unsupported_count
        );
    }
    if view.net.is_empty() {
        if view.unsupported_count == 0 {
            let _ = writeln!(out, "  (flat — no open positions)");
        } else {
            let _ = writeln!(
                out,
                "  (no supported positions shown; account is NOT confirmed flat due to {} unsupported row(s))",
                view.unsupported_count
            );
        }
        return;
    }
    let _ = writeln!(
        out,
        "{:<18} {:<5} {:>7} {:>10} {:>10} {:>12}",
        "INSTRUMENT", "PROD", "QTY", "AVG", "LTP", "PNL"
    );
    for row in &view.net {
        let sym = format!("{}:{}", row.exchange, row.tradingsymbol);
        let _ = writeln!(
            out,
            "{:<18} {:<5} {:>7} {:>10} {:>10} {:>12}",
            sym,
            format!("{:?}", row.product),
            row.quantity,
            row.average_price.to_string(),
            row.last_price.to_string(),
            row.total_pnl.to_string(),
        );
    }
}

fn render_orders<W: Write>(view: &OrderListReply, out: &mut W) {
    let _ = writeln!(
        out,
        "Orders · {} [{}] ({})",
        view.account_id,
        view.mode,
        view.orders.len()
    );
    if view.orders.is_empty() {
        let _ = writeln!(out, "  (none)");
        return;
    }
    let _ = writeln!(
        out,
        "{:<36} {:<14} {:<4} {:<5} {:>9} {:<18}",
        "INTERNAL_ID", "INSTRUMENT", "SIDE", "PROD", "FILL/QTY", "STATE"
    );
    for row in &view.orders {
        let sym = format!("{}:{}", row.exchange, row.tradingsymbol);
        let _ = writeln!(
            out,
            "{:<36} {:<14} {:<4} {:<5} {:>4}/{:<4} {:<18}",
            row.internal_id,
            sym,
            row.side,
            row.product,
            row.filled_quantity,
            row.quantity,
            order_state(row),
        );
    }
}

fn order_state(row: &OrderRowReply) -> String {
    match &row.state {
        Value::String(state) => state.clone(),
        other => other.to_string(),
    }
}

fn render_doctor<W: Write>(view: &DoctorReply, out: &mut W) {
    let _ = writeln!(
        out,
        "OM Doctor · {} [{:?}] · halted={} · locked={}",
        view.account_id, view.mode, view.is_halted, view.trading_lock.is_locked
    );
    let _ = writeln!(
        out,
        "  premarket: {} | audit_chain: {} | instruments: {} | stale_tokens: {}",
        view.premarket.verdict,
        if view.audit_chain.ok { "OK" } else { "FAILED" },
        view.instruments_loaded,
        view.stale_token_count,
    );
    if let Some(reason) = &view.broker_degraded_reason {
        let _ = writeln!(out, "  broker_degraded: {reason}");
    }
    if let Some(err) = &view.last_reconcile_error {
        let _ = writeln!(out, "  last_reconcile_error: {err}");
    }
    if !view.unverified_prior_day_orders.is_empty() {
        let _ = writeln!(
            out,
            "  WARNING: {} unverified prior-day order(s) require `tt order resolve-eod`",
            view.unverified_prior_day_orders.len()
        );
    }
}

fn render_risk_status<W: Write>(view: &RiskStatusReply, out: &mut W) {
    let _ = writeln!(
        out,
        "Risk Status · {} [{}] · halted={} · locked={}",
        view.account_id, view.mode, view.is_halted, view.is_locked
    );
    if let Some(reason) = &view.halt_reason {
        let _ = writeln!(out, "  halt_reason: {reason}");
    }
    if let Some(reason) = &view.lock_reason {
        let _ = writeln!(out, "  lock_reason: {reason}");
    }
    let _ = writeln!(
        out,
        "  bod_capital: {} | consecutive_rejects: {} | idle_lock_timeout_secs: {}",
        view.bod_capital.as_deref().unwrap_or("-"),
        view.consecutive_rejects,
        view.idle_lock_timeout_secs,
    );
}

fn render_quote<W: Write>(view: &QuoteReply, out: &mut W) {
    let volume = view
        .volume_traded
        .map_or_else(|| "-".to_string(), |v| v.to_string());
    let _ = writeln!(
        out,
        "{}:{}  LTP={}  vol={}  freshness={}",
        view.exchange, view.tradingsymbol, view.last_price, volume, view.freshness,
    );
    if view.depth_buy.is_empty() && view.depth_sell.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "  {:<26} | {:<26}",
        "BID (qty x price [ord])", "ASK (price x qty [ord])"
    );
    let rows = view.depth_buy.len().max(view.depth_sell.len());
    for i in 0..rows {
        let bid = depth_bid(view.depth_buy.get(i));
        let ask = depth_ask(view.depth_sell.get(i));
        let _ = writeln!(out, "  {bid:<26} | {ask:<26}");
    }
}

fn depth_bid(level: Option<&DepthLevelReply>) -> String {
    level.map_or_else(
        || "-".to_string(),
        |level| format!("{} x {} [{}]", level.quantity, level.price, level.orders),
    )
}

fn depth_ask(level: Option<&DepthLevelReply>) -> String {
    level.map_or_else(
        || "-".to_string(),
        |level| format!("{} x {} [{}]", level.price, level.quantity, level.orders),
    )
}

fn render_session_login<W: Write>(view: &SessionLoginReply, out: &mut W) {
    let _ = writeln!(
        out,
        "Session Login Pending · {} [{}]",
        view.account_id, view.mode
    );
    let _ = writeln!(out, "  open URL:     {}", view.login_url);
    let _ = writeln!(
        out,
        "  callback URL: {} (waiting up to {}s)",
        view.callback_url, view.timeout_secs
    );
    let _ = writeln!(
        out,
        "  next step:    complete login in your browser, then run `tt session status`"
    );
}
