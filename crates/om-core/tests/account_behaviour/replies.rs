//! What the account's own replies contain, field by field. Clients read these names.

use super::support::{price, Rig, ACCOUNT, INFY, PAPER};
use om_broker::PositionEntry;
use om_domain::{Exchange, Money, Product};
use om_ipc::IpcCommand;
use serde_json::{json, Value};

fn fields(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected an object, got {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

fn money(raw: &str) -> Money {
    Money::from_str_exact(raw).unwrap()
}

#[tokio::test]
async fn positions_reply_carries_every_broker_field_unchanged() {
    let rig = Rig::start();
    let held = PositionEntry {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: INFY,
        product: Product::MIS,
        quantity: -7,
        overnight_quantity: 3,
        average_price: price("1500.05"),
        last_price: price("1499.50"),
        realised_pnl: money("12.50"),
        unrealised_pnl: money("3.85"),
        total_pnl: money("16.35"),
    };
    *rig.broker.positions.lock().unwrap() = Some(vec![held]);

    let reply = rig
        .send(IpcCommand::Positions {
            account_id: ACCOUNT.into(),
            mode: PAPER,
        })
        .await;

    assert_eq!(
        reply.data.unwrap(),
        json!({
            "account_id": ACCOUNT,
            "mode": "Paper",
            "net": [{
                "exchange": "NSE",
                "tradingsymbol": "INFY",
                "instrument_token": INFY,
                "product": "MIS",
                "quantity": -7,
                "overnight_quantity": 3,
                "average_price": "1500.05",
                "last_price": "1499.50",
                "realised_pnl": "12.50",
                "unrealised_pnl": "3.85",
                "total_pnl": "16.35",
            }],
            "day": [],
            "unsupported_count": 0,
        })
    );
}

#[tokio::test]
async fn doctor_reply_keeps_every_field_clients_can_read() {
    let rig = Rig::start();
    let reply = rig
        .send(IpcCommand::Doctor {
            account_id: ACCOUNT.into(),
            mode: PAPER,
        })
        .await;
    let doctor = reply.data.unwrap();

    assert_eq!(
        fields(&doctor),
        [
            "accepted_differences_count",
            "account_id",
            "audit_chain",
            "broker_degraded_reason",
            "executor_recovered",
            "feed_health",
            "history_sink",
            "instruments_loaded",
            "is_halted",
            "last_reconcile_error",
            "last_reconciliation",
            "mode",
            "premarket",
            "queue_stats",
            "recent_warnings",
            "stale_token_count",
            "trading_lock",
            "unsubscribed_over_limit",
            "unverified_prior_day_orders",
        ]
    );
    assert_eq!(
        fields(&doctor["trading_lock"]),
        [
            "idle_lock_timeout_secs",
            "is_locked",
            "lock_reason",
            "locked_utc"
        ]
    );
    assert_eq!(
        fields(&doctor["premarket"]),
        [
            "checked_utc",
            "checks",
            "halt_automation",
            "mode",
            "verdict"
        ]
    );
    assert_eq!(
        fields(&doctor["premarket"]["checks"][0]),
        ["detail", "id", "label", "status"]
    );
    assert_eq!(
        fields(&doctor["audit_chain"]),
        ["entries_checked", "latest_seq", "ok"]
    );
    assert_eq!(doctor["mode"], "Paper");
    assert_eq!(doctor["executor_recovered"], true);
    assert_eq!(doctor["instruments_loaded"], 2);
    assert_eq!(doctor["broker_degraded_reason"], Value::Null);
}
