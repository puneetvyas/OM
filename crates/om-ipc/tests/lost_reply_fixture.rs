//! Which commands may have changed an order if their reply is lost (`CLI-5`, exit 7).
//!
//! The desktop app answers this question in TypeScript. Both sides are checked against
//! `fixtures/lost_reply.json`, which is written from the Rust answer here. After a deliberate
//! change, run `OM_UPDATE_FIXTURES=1 cargo test -p om-ipc --test lost_reply_fixture`.

use om_ipc::IpcCommand;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Every command as it looks on the wire. A command with a `confirm` flag appears both ways.
fn samples() -> Vec<Value> {
    let id = "01890a5d-ac96-774b-bcce-b302099a8057";
    let scoped = |op: &str, extra: Value| {
        let mut command = json!({ "op": op, "account_id": "A", "mode": "Paper" });
        let fields = command.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        command
    };
    let range = json!({
        "instrument_token": 408065,
        "from_utc": "2027-01-04T03:45:00Z",
        "to_utc": "2027-01-04T10:00:00Z",
        "limit": null,
    });
    let history = |op: &str, extra: Value| {
        let mut command = range.clone();
        let fields = command.as_object_mut().unwrap();
        fields.insert("op".into(), json!(op));
        fields.extend(extra.as_object().unwrap().clone());
        command
    };
    let mut commands = vec![
        json!({ "op": "ping" }),
        scoped("doctor", json!({})),
        scoped("session_status", json!({})),
        scoped("session_login", json!({ "timeout_secs": 120 })),
        scoped("session_premarket", json!({})),
        scoped("session_logout", json!({})),
        json!({ "op": "instruments_search", "query": "INFY", "exchange": null,
                "instrument_type": null, "expiry": null, "strike": null, "limit": 10 }),
        json!({ "op": "quote_get", "exchange": "NSE", "tradingsymbol": "INFY",
                "include_depth": false }),
        json!({ "op": "quotes_batch", "instruments": [["NSE", "INFY"]], "include_depth": false }),
        history("history_ticks", json!({})),
        history(
            "history_candles",
            json!({ "interval": "Minute1", "include_incomplete": false }),
        ),
        json!({ "op": "history_health" }),
        scoped("order_list", json!({ "open_only": true, "limit": 50 })),
        scoped("order_show", json!({ "internal_id": id })),
        scoped(
            "order_settle_modify",
            json!({ "internal_id": id, "sent_version": 3 }),
        ),
        scoped("positions", json!({})),
        scoped("holdings", json!({})),
        scoped("funds", json!({})),
        scoped("risk_status", json!({})),
        scoped("risk_halt", json!({ "note": null })),
        scoped("risk_lock", json!({ "note": null })),
        scoped("backup_create", json!({ "out_path": "/tmp/a.ombackup" })),
        scoped("backup_verify", json!({ "path": "/tmp/a.ombackup" })),
        scoped("reconcile_now", json!({})),
    ];
    for confirm in [false, true] {
        commands.extend([
            scoped(
                "order_place",
                json!({ "exchange": "NSE", "tradingsymbol": "INFY", "side": "Buy",
                        "product": "MIS", "order_type": "Limit", "validity": "Day",
                        "quantity": 10, "price": "1500.00", "trigger_price": null,
                        "planned_stop_price": null, "market_protection": null, "role": "Entry",
                        "request_id": "r-1", "confirm": confirm, "confirm_warnings": false,
                        "override_note": null }),
            ),
            scoped(
                "order_confirm_draft",
                json!({ "internal_id": id, "confirm": confirm, "override_note": null }),
            ),
            scoped(
                "order_modify",
                json!({ "internal_id": id, "new_order_type": null, "new_validity": null,
                        "new_quantity": 5, "new_price": null, "new_trigger_price": null,
                        "new_market_protection": null, "expected_version": null, "confirm": confirm,
                        "confirm_warnings": false, "override_note": null }),
            ),
            scoped(
                "order_cancel",
                json!({ "internal_id": id, "reason": "test", "confirm": confirm }),
            ),
            scoped(
                "order_resolve_prior_day",
                json!({ "internal_id": id, "final_filled_qty": 0, "confirm": confirm,
                        "note": "checked" }),
            ),
            scoped(
                "risk_resume",
                json!({ "confirm": confirm, "note": "checked" }),
            ),
            scoped(
                "risk_flatten",
                json!({ "confirm": confirm, "note": null, "symbols": null,
                        "bounded_limit_prices": null }),
            ),
            scoped("risk_unlock", json!({ "confirm": confirm, "note": "back" })),
        ]);
    }
    commands
}

/// Every command name serde accepts, taken from its "expected one of" error, so a new command
/// cannot be left out of the samples unnoticed.
fn every_op() -> BTreeSet<String> {
    let error = serde_json::from_value::<IpcCommand>(json!({ "op": "?" })).unwrap_err();
    error
        .to_string()
        .split('`')
        .skip(3)
        .step_by(2)
        .map(String::from)
        .collect()
}

#[test]
fn the_shared_list_of_lost_reply_outcomes_matches_rust() {
    let cases: Vec<Value> = samples()
        .into_iter()
        .map(|wire| {
            let command: IpcCommand = serde_json::from_value(wire.clone())
                .unwrap_or_else(|e| panic!("not a command: {e}: {wire}"));
            json!({
                "command": serde_json::to_value(&command).unwrap(),
                "may_change_orders": command.may_change_orders(),
            })
        })
        .collect();
    let sampled: BTreeSet<String> = cases
        .iter()
        .map(|case| case["command"]["op"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(sampled, every_op(), "give every command a sample");

    let written = serde_json::to_string_pretty(&cases).unwrap() + "\n";
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lost_reply.json");
    if std::env::var_os("OM_UPDATE_FIXTURES").is_some() {
        std::fs::write(&path, &written).unwrap();
    }
    assert!(
        std::fs::read_to_string(&path).unwrap_or_default() == written,
        "{} is out of date; see the top of this file",
        path.display()
    );
}
