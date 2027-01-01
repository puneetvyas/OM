//! Printing replies: data on stdout, everything else on stderr (`CLI-4`).
//!
//! When `--json` is passed, emits the strict versioned [`IpcResponse`] envelope on `stdout`.
//! Otherwise renders concise, keyboard-trader-friendly tables and status banners (showing
//! account, mode, halt, and lock status per `ACC-6`) with pretty JSON fallback for detail views.

use om_ipc::IpcResponse;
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
            if data.get("preview").and_then(Value::as_bool) == Some(true) {
                let _ = writeln!(
                    stderr,
                    "PREVIEW ONLY (no order sent; pass --confirm to execute)"
                );
            }
            if !render_human_summary(data, stdout) {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
                );
            }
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

/// Renders compact human-readable views for common trader commands; returns `false` when the
/// response shape is unrecognized so callers fall back to pretty-printed JSON.
fn render_human_summary<W: Write>(data: &Value, out: &mut W) -> bool {
    if data.get("preview").and_then(Value::as_bool) == Some(true) {
        return false;
    }

    // 1) `tt positions`
    if let (Some(net), Some(account)) = (
        data.get("net").and_then(Value::as_array),
        data.get("account_id").and_then(Value::as_str),
    ) {
        let mode = str_field(data, "mode");
        let unsupported = data
            .get("unsupported_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let _ = writeln!(out, "Positions · {account} [{mode}] ({} net)", net.len());
        if unsupported > 0 {
            let _ = writeln!(
                out,
                "  WARNING: {unsupported} unsupported broker position row(s) omitted; position view is INCOMPLETE"
            );
        }
        if net.is_empty() {
            if unsupported == 0 {
                let _ = writeln!(out, "  (flat — no open positions)");
            } else {
                let _ = writeln!(
                    out,
                    "  (no supported positions shown; account is NOT confirmed flat due to {unsupported} unsupported row(s))"
                );
            }
            return true;
        }
        let _ = writeln!(
            out,
            "{:<18} {:<5} {:>7} {:>10} {:>10} {:>12}",
            "INSTRUMENT", "PROD", "QTY", "AVG", "LTP", "PNL"
        );
        for p in net {
            let sym = format!(
                "{}:{}",
                str_field(p, "exchange"),
                str_field(p, "tradingsymbol")
            );
            let _ = writeln!(
                out,
                "{:<18} {:<5} {:>7} {:>10} {:>10} {:>12}",
                sym,
                str_field(p, "product"),
                p.get("quantity").and_then(Value::as_i64).unwrap_or(0),
                str_field(p, "average_price"),
                str_field(p, "last_price"),
                str_field(p, "total_pnl"),
            );
        }
        return true;
    }

    // 2) `tt order list`
    if let (Some(orders), Some(account)) = (
        data.get("orders").and_then(Value::as_array),
        data.get("account_id").and_then(Value::as_str),
    ) {
        let mode = str_field(data, "mode");
        let _ = writeln!(out, "Orders · {account} [{mode}] ({})", orders.len());
        if orders.is_empty() {
            let _ = writeln!(out, "  (none)");
            return true;
        }
        let _ = writeln!(
            out,
            "{:<36} {:<14} {:<4} {:<5} {:>9} {:<18}",
            "INTERNAL_ID", "INSTRUMENT", "SIDE", "PROD", "FILL/QTY", "STATE"
        );
        for o in orders {
            let sym = format!(
                "{}:{}",
                str_field(o, "exchange"),
                str_field(o, "tradingsymbol")
            );
            let filled = o
                .get("filled_quantity")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let qty = o.get("quantity").and_then(Value::as_u64).unwrap_or(0);
            let state = match o.get("state") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "-".into(),
            };
            let _ = writeln!(
                out,
                "{:<36} {:<14} {:<4} {:<5} {:>4}/{:<4} {:<18}",
                str_field(o, "internal_id"),
                sym,
                str_field(o, "side"),
                str_field(o, "product"),
                filled,
                qty,
                state,
            );
        }
        return true;
    }

    // 3) `tt doctor`
    if data.get("premarket").is_some() && data.get("audit_chain").is_some() {
        let account = str_field(data, "account_id");
        let mode = str_field(data, "mode");
        let halted = data
            .get("is_halted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let locked = data
            .get("trading_lock")
            .and_then(|l| l.get("is_locked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let audit_ok = data
            .get("audit_chain")
            .and_then(|a| a.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let verdict = data
            .get("premarket")
            .and_then(|p| p.get("verdict"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let _ = writeln!(
            out,
            "OM Doctor · {account} [{mode}] · halted={halted} · locked={locked}"
        );
        let _ = writeln!(
            out,
            "  premarket: {verdict} | audit_chain: {} | instruments: {} | stale_tokens: {}",
            if audit_ok { "OK" } else { "FAILED" },
            data.get("instruments_loaded")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            data.get("stale_token_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        if let Some(reason) = data.get("broker_degraded_reason").and_then(Value::as_str) {
            let _ = writeln!(out, "  broker_degraded: {reason}");
        }
        if let Some(err) = data.get("last_reconcile_error").and_then(Value::as_str) {
            let _ = writeln!(out, "  last_reconcile_error: {err}");
        }
        if let Some(unverified) = data
            .get("unverified_prior_day_orders")
            .and_then(Value::as_array)
        {
            if !unverified.is_empty() {
                let _ = writeln!(
                    out,
                    "  WARNING: {} unverified prior-day order(s) require `tt order resolve-eod`",
                    unverified.len()
                );
            }
        }
        return true;
    }

    // 4) `tt risk status`
    if data.get("active_risk_config").is_some() && data.get("is_halted").is_some() {
        let account = str_field(data, "account_id");
        let mode = str_field(data, "mode");
        let halted = data
            .get("is_halted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let locked = data
            .get("is_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let _ = writeln!(
            out,
            "Risk Status · {account} [{mode}] · halted={halted} · locked={locked}"
        );
        if let Some(reason) = data.get("halt_reason").and_then(Value::as_str) {
            let _ = writeln!(out, "  halt_reason: {reason}");
        }
        if let Some(reason) = data.get("lock_reason").and_then(Value::as_str) {
            let _ = writeln!(out, "  lock_reason: {reason}");
        }
        let _ = writeln!(
            out,
            "  bod_capital: {} | consecutive_rejects: {} | idle_lock_timeout_secs: {}",
            str_field(data, "bod_capital"),
            data.get("consecutive_rejects")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            data.get("idle_lock_timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        return true;
    }

    // 5) `tt quote`
    if data.get("last_price").is_some() && data.get("instrument_token").is_some() {
        let _ = writeln!(
            out,
            "{}:{}  LTP={}  vol={}  freshness={}",
            str_field(data, "exchange"),
            str_field(data, "tradingsymbol"),
            str_field(data, "last_price"),
            data.get("volume_traded")
                .and_then(Value::as_u64)
                .map_or_else(|| "-".into(), |v| v.to_string()),
            data.get("freshness")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
        );
        let bids = data
            .get("depth_buy")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let asks = data
            .get("depth_sell")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !bids.is_empty() || !asks.is_empty() {
            let _ = writeln!(
                out,
                "  {:<26} | {:<26}",
                "BID (qty x price [ord])", "ASK (price x qty [ord])"
            );
            let rows = bids.len().max(asks.len());
            for i in 0..rows {
                let bid_str = bids.get(i).map_or_else(
                    || "-".to_string(),
                    |b| {
                        format!(
                            "{} x {} [{}]",
                            b.get("quantity").and_then(Value::as_u64).unwrap_or(0),
                            str_field(b, "price"),
                            b.get("orders").and_then(Value::as_u64).unwrap_or(0),
                        )
                    },
                );
                let ask_str = asks.get(i).map_or_else(
                    || "-".to_string(),
                    |a| {
                        format!(
                            "{} x {} [{}]",
                            str_field(a, "price"),
                            a.get("quantity").and_then(Value::as_u64).unwrap_or(0),
                            a.get("orders").and_then(Value::as_u64).unwrap_or(0),
                        )
                    },
                );
                let _ = writeln!(out, "  {bid_str:<26} | {ask_str:<26}");
            }
        }
        return true;
    }

    // 6) `tt session login`
    if let (Some(login_url), Some(callback_url)) = (
        data.get("login_url").and_then(Value::as_str),
        data.get("callback_url").and_then(Value::as_str),
    ) {
        let account = str_field(data, "account_id");
        let mode = str_field(data, "mode");
        let timeout = data
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let _ = writeln!(out, "Session Login Pending · {account} [{mode}]");
        let _ = writeln!(out, "  open URL:     {login_url}");
        let _ = writeln!(
            out,
            "  callback URL: {callback_url} (waiting up to {timeout}s)"
        );
        let _ = writeln!(
            out,
            "  next step:    complete login in your browser, then run `tt session status`"
        );
        return true;
    }

    false
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("-")
}
