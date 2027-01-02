//! What the service says about an order's price before sending it and its state after it ends.

use super::support::{instrument, place, price, Rig, ACCOUNT, INFY, PAPER};
use om_domain::{Exchange, OrderType};
use om_ipc::{exit_codes, IpcCommand, ModifyOrderParams, PlaceOrderParams};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::time::Duration;
use uuid::Uuid;

pub fn modify(internal_id: Uuid, change: impl FnOnce(&mut ModifyOrderParams)) -> IpcCommand {
    let mut params = ModifyOrderParams {
        account_id: ACCOUNT.into(),
        mode: PAPER,
        internal_id,
        new_order_type: None,
        new_validity: None,
        new_quantity: None,
        new_price: None,
        new_trigger_price: None,
        new_market_protection: None,
        expected_version: None,
        confirm: true,
        confirm_warnings: true,
        override_note: Some("test".into()),
    };
    change(&mut params);
    IpcCommand::OrderModify(Box::new(params))
}

/// Rests a buy below the market and returns its ID.
pub async fn resting_order(rig: &Rig) -> Uuid {
    let placed = rig.place(|p| p.price = Some(price("1490.00"))).await;
    let data = placed.data.expect("placed");
    serde_json::from_value(data["internal_id"].clone()).unwrap()
}

pub async fn order(rig: &Rig, internal_id: Uuid) -> Value {
    let reply = rig
        .send(IpcCommand::OrderShow {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id,
        })
        .await;
    reply.data.expect("order")["order"].clone()
}

async fn only_order(rig: &Rig) -> Value {
    let reply = rig
        .send(IpcCommand::OrderList {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            open_only: false,
            limit: 10,
        })
        .await;
    let orders = reply.data.expect("orders")["orders"].clone();
    assert_eq!(orders.as_array().map(Vec::len), Some(1));
    orders[0].clone()
}

#[tokio::test]
async fn a_price_between_ticks_is_refused_in_preview_and_on_confirm() {
    let rig = Rig::start();
    for confirm in [false, true] {
        let reply = rig
            .place(|p: &mut PlaceOrderParams| {
                p.price = Some(price("1480.03"));
                p.confirm = confirm;
            })
            .await;
        assert_eq!(reply.exit_code, exit_codes::INVALID_INPUT, "{reply:?}");
        let error = reply.error.unwrap();
        assert_eq!(error.code, "PRICE_NOT_ON_TICK");
        assert_eq!(
            error.message,
            "limit price 1480.03 is not a multiple of the 0.05 tick size for NSE:INFY; the nearest prices are 1480.00 and 1480.05"
        );
    }
    assert_eq!(rig.order_count().await, 0);
}

/// The arithmetic on such a price must not stop the thread that also serves Halt.
#[tokio::test]
async fn an_enormous_price_between_ticks_is_refused_and_the_account_still_answers() {
    let rig = Rig::start();
    let mut infy = instrument(Exchange::NSE, "INFY", INFY);
    infy.tick_size = rust_decimal::Decimal::new(3, 2);
    rig.hub
        .load_instruments(vec![infy], Some(chrono::Utc::now().date_naive()));
    let reply = rig
        .place(|p| {
            p.price = Some(price("10000000000000000000000000000"));
            p.confirm = false;
        })
        .await;
    assert_eq!(reply.exit_code, exit_codes::INVALID_INPUT, "{reply:?}");
    assert_eq!(reply.error.unwrap().code, "PRICE_NOT_ON_TICK");
    assert!(rig.halt().await.ok);
}

#[tokio::test]
async fn an_order_the_risk_gate_refuses_is_blocked_and_not_rejected() {
    let rig = Rig::start();
    assert!(rig.halt().await.ok);
    let reply = rig.place(|_| {}).await;
    assert_eq!(reply.exit_code, exit_codes::BLOCKED, "{reply:?}");
    let order = only_order(&rig).await;
    assert_eq!(order["state"], "Blocked");
    assert_eq!(order["broker_sub_status"], Value::Null);
}

#[tokio::test]
async fn too_many_requests_has_its_own_exit_code() {
    let refused = om_risk::PaperFault::Reject {
        plain_reason: "no".into(),
        raw_reason: "no".into(),
    };
    let not_sent = om_risk::PaperFault::NotSent("offline".into());
    let too_many = om_risk::PaperFault::RateLimited("429".into());
    for (fault, exit_code, code) in [
        (refused, exit_codes::BROKER_REJECTED, "BROKER_REJECTED"),
        (not_sent, exit_codes::BROKER_REJECTED, "BROKER_REJECTED"),
        (too_many, exit_codes::INFRA_ERROR, "BROKER_RATE_LIMITED"),
    ] {
        let rig = Rig::start();
        rig.broker.paper.inject_place_fault(fault);
        let reply = rig.place(|_| {}).await;
        assert_eq!(reply.exit_code, exit_code, "{reply:?}");
        assert_eq!(reply.error.unwrap().code, code);
        assert_eq!(only_order(&rig).await["state"], "NotFilled");
    }
}

#[tokio::test]
async fn a_trigger_price_between_ticks_is_refused() {
    let rig = Rig::start();
    let reply = rig
        .send(place(|p| {
            p.order_type = OrderType::StopLossLimit;
            p.price = Some(price("1510.00"));
            p.trigger_price = Some(price("1505.01"));
            p.confirm = false;
        }))
        .await;
    let error = reply.error.unwrap();
    assert_eq!(error.code, "PRICE_NOT_ON_TICK");
    assert!(
        error.message.starts_with("trigger price 1505.01"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_modify_to_a_price_between_ticks_leaves_the_order_as_it_was() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    for confirm in [false, true] {
        let reply = rig
            .send(modify(id, |p| {
                p.new_price = Some(price("1489.99"));
                p.confirm = confirm;
            }))
            .await;
        assert_eq!(reply.exit_code, exit_codes::INVALID_INPUT, "{reply:?}");
        assert_eq!(reply.error.unwrap().code, "PRICE_NOT_ON_TICK");
    }
    let order = order(&rig, id).await;
    assert_eq!(order["price"], "1490.00");
    assert_eq!(order["mod_count"], 0);
}

#[tokio::test]
async fn a_cancelled_order_keeps_the_brokers_final_status() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let cancelled = rig
        .send(IpcCommand::OrderCancel {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: id,
            reason: "test".into(),
            confirm: true,
        })
        .await;
    assert_eq!(cancelled.exit_code, 0, "{cancelled:?}");
    let order = order(&rig, id).await;
    assert_eq!(order["state"], "NotFilled");
    assert_eq!(order["broker_sub_status"], "Cancelled");
    assert_eq!(order["reject_reason_plain"], "Cancelled by user");
}

#[tokio::test]
async fn a_filled_order_keeps_the_brokers_final_status() {
    let rig = Rig::start();
    let placed = rig.place(|p| p.price = Some(price("1510.00"))).await;
    let id = serde_json::from_value(placed.data.unwrap()["internal_id"].clone()).unwrap();
    let order = order(&rig, id).await;
    assert_eq!(order["state"], "Filled");
    assert_eq!(order["broker_sub_status"], "Complete");
}

#[tokio::test]
async fn the_rate_cap_holds_at_the_broker_when_calls_arrive_late() {
    let rig = Rig::start_configured(
        super::support::ledger(),
        |c| {
            c.risk.internal_max_orders_per_sec = 8;
            c.risk.duplicate_order_window_secs = 1;
        },
        |broker| broker.slow_places.store(8, Ordering::Relaxed),
    );
    for i in 0..12 {
        let reply = rig
            .place(|p| {
                p.quantity = 1;
                p.price = Some(price(&format!("{}.00", 1480 + i)));
            })
            .await;
        assert!(reply.ok, "{reply:?}");
    }
    let sent = || rig.broker.place_log.lock().unwrap().len();
    for _ in 0..60 {
        if sent() == 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = rig.broker.place_log.lock().unwrap().clone();
    assert_eq!(log.len(), 12);
    for nine in log.windows(9) {
        let span = nine[8].0 - nine[0].0;
        assert!(span >= Duration::from_secs(1), "nine orders in {span:?}");
    }
}

#[tokio::test]
async fn a_modify_of_an_order_that_changed_since_review_is_refused() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let reviewed = rig
        .send(modify(id, |p| {
            p.new_price = Some(price("1480.00"));
            p.confirm = false;
        }))
        .await;
    let version = reviewed.data.unwrap()["current"]["version"].as_u64();
    let elsewhere = rig.send(modify(id, |p| p.new_quantity = Some(5))).await;
    assert_eq!(elsewhere.exit_code, 0, "{elsewhere:?}");

    let stale = rig
        .send(modify(id, |p| {
            p.new_price = Some(price("1480.00"));
            p.expected_version = version;
        }))
        .await;
    assert_eq!(stale.exit_code, exit_codes::BLOCKED);
    assert_eq!(stale.error.unwrap().code, "ORDER_CHANGED");
    let now = order(&rig, id).await;
    assert_eq!(now["price"], "1490.00");

    let current = rig
        .send(modify(id, |p| {
            p.new_price = Some(price("1480.00"));
            p.expected_version = now["version"].as_u64();
        }))
        .await;
    assert_eq!(current.exit_code, 0, "{current:?}");
}

#[tokio::test]
async fn an_order_the_broker_refuses_at_once_is_marked_rejected() {
    let rig = Rig::start();
    rig.broker.reject_places.store(true, Ordering::Relaxed);
    let reply = rig.place(|_| {}).await;
    assert_eq!(reply.exit_code, exit_codes::BROKER_REJECTED, "{reply:?}");
    let order = only_order(&rig).await;
    assert_eq!(order["state"], "NotFilled");
    assert_eq!(order["broker_sub_status"], "Rejected");
    assert_eq!(order["broker_order_id"], Value::Null);
}

#[tokio::test]
async fn a_saved_draft_whose_price_is_now_off_tick_is_refused() {
    let rig = Rig::start();
    let held = rig
        .place(|p| {
            p.price = Some(price("1600.05"));
            p.confirm_warnings = false;
            p.override_note = None;
        })
        .await;
    let detail = held.error.expect("held for its warnings").detail.unwrap();
    let id: Uuid = serde_json::from_value(detail["draft_internal_id"].clone()).unwrap();
    let mut infy = instrument(Exchange::NSE, "INFY", INFY);
    infy.tick_size = rust_decimal::Decimal::new(10, 2);
    rig.hub
        .load_instruments(vec![infy], Some(chrono::Utc::now().date_naive()));

    for confirm in [false, true] {
        let reply = rig
            .send(IpcCommand::OrderConfirmDraft {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                internal_id: id,
                confirm,
                override_note: Some("test".into()),
            })
            .await;
        assert_eq!(reply.exit_code, exit_codes::INVALID_INPUT, "{reply:?}");
        assert_eq!(reply.error.unwrap().code, "PRICE_NOT_ON_TICK");
    }
    assert!(rig.broker.place_log.lock().unwrap().is_empty());
}
