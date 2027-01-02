//! What happens to a modify when the broker reports something while it is being prepared.

use super::order_terms::{modify, order, resting_order};
use super::support::{price, tick, Rig, ACCOUNT, INFY, PAPER};
use om_broker::{BrokerAdapter, PlaceOrderRequest};
use om_domain::{ClientTag, Exchange, OrderRole, OrderSource, OrderType, Product, Side, Validity};
use om_ipc::{exit_codes, IpcCommand};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Buys 10 INFY and rests a sell of 2 above the market.
async fn long_ten_with_a_resting_sell_of_two(rig: &Rig) -> Uuid {
    let bought = rig.place(|p| p.price = Some(price("1510.00"))).await;
    assert!(bought.ok, "{bought:?}");
    resting_sell(rig, 2, "1550.00").await
}

async fn resting_sell(rig: &Rig, quantity: u64, at: &str) -> Uuid {
    let sell = rig
        .place(|p| {
            p.side = Side::Sell;
            p.quantity = quantity;
            p.price = Some(price(at));
        })
        .await;
    serde_json::from_value(sell.data.expect("placed")["internal_id"].clone()).unwrap()
}

/// Lets the reads that follow from earlier fills finish, so the next one belongs to a command.
pub async fn quiet() {
    tokio::time::sleep(Duration::from_millis(600)).await;
}

#[tokio::test]
async fn a_modify_of_an_order_that_fills_while_it_is_prepared_is_refused() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    quiet().await;
    let hub = Arc::clone(&rig.hub);
    rig.after_position_read(move || {
        hub.ingest_tick(tick(INFY, "1485.00", chrono::Utc::now()), Instant::now());
    });
    let reply = rig.send(modify(id, |p| p.new_quantity = Some(20))).await;
    assert_eq!(reply.exit_code, exit_codes::BLOCKED, "{reply:?}");
    assert_eq!(reply.error.unwrap().code, "ORDER_CHANGED");
    assert_eq!(order(&rig, id).await["state"], "Filled");
}

#[tokio::test]
async fn a_halt_waits_for_at_most_one_margin_estimate_of_a_modify() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    quiet().await;
    let before = rig.broker.margin_estimates.load(Ordering::Relaxed);
    let (account, runtime) = (rig.account.clone(), tokio::runtime::Handle::current());
    let (halted, halt) = std::sync::mpsc::channel();
    rig.during_margin_estimate(move || {
        let command = IpcCommand::RiskHalt {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            note: None,
        };
        let task = runtime.spawn(async move { account.execute("test".into(), command).await });
        halted.send(task).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    });
    let reply = rig.send(modify(id, |p| p.new_quantity = Some(5))).await;
    assert!(!reply.ok, "{reply:?}");
    assert!(halt.recv().unwrap().await.unwrap().ok);
    let estimates = rig.broker.margin_estimates.load(Ordering::Relaxed) - before;
    assert_eq!(estimates, 1);
}

/// The fill frees the other exit's quantity, so it must not be judged against the old position.
#[tokio::test]
async fn a_modify_is_judged_on_positions_read_after_another_exit_fills() {
    let rig = Rig::start();
    let id = long_ten_with_a_resting_sell_of_two(&rig).await;
    resting_sell(&rig, 8, "1540.00").await;
    quiet().await;
    let hub = Arc::clone(&rig.hub);
    rig.after_position_read(move || {
        hub.ingest_tick(tick(INFY, "1545.00", chrono::Utc::now()), Instant::now());
    });
    let reply = rig
        .send(modify(id, |p| {
            p.new_quantity = Some(8);
            p.confirm_warnings = false;
            p.override_note = None;
        }))
        .await;
    let judged = reply.error.expect("held for warnings").detail.unwrap();
    assert_eq!(judged["evaluation"]["is_strictly_risk_reducing"], false);
    assert_eq!(order(&rig, id).await["quantity"], 2);
}

/// The position shrinks through an order OM does not know, so nothing was reserved for it.
#[tokio::test]
async fn a_modify_that_only_closed_when_it_was_prepared_is_judged_again() {
    let rig = Rig::start();
    let id = long_ten_with_a_resting_sell_of_two(&rig).await;
    quiet().await;
    let raise = |p: &mut om_ipc::ModifyOrderParams| {
        p.new_quantity = Some(8);
        p.confirm_warnings = false;
        p.override_note = None;
    };
    let broker = Arc::clone(&rig.broker);
    rig.after_position_read(move || {
        broker.paper.place_order(&sold_elsewhere(8)).unwrap();
    });
    let reply = rig.send(modify(id, raise)).await;
    let judged = reply.error.expect("held for warnings").detail.unwrap();
    assert_eq!(judged["evaluation"]["is_strictly_risk_reducing"], false);
    assert_eq!(order(&rig, id).await["quantity"], 2);
}

/// A sell of INFY below the market, placed by another client.
fn sold_elsewhere(quantity: u64) -> PlaceOrderRequest {
    PlaceOrderRequest {
        internal_id: Uuid::now_v7(),
        client_tag: ClientTag::generate(OrderRole::Entry),
        source: OrderSource::External,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        side: Side::Sell,
        product: Product::MIS,
        order_type: OrderType::Limit,
        validity: Validity::Day,
        quantity,
        price: Some(price("1490.00")),
        trigger_price: None,
        market_protection: None,
        confirm: true,
    }
}
