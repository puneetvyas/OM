//! Settling an order left over from an earlier day.

use super::support::{ledger, price, Rig, ACCOUNT, INFY, PAPER};
use chrono::{DateTime, Duration, Utc};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Exchange, Order, OrderEvent, OrderRole, OrderSource,
    OrderType, Product, Side, Validity,
};
use om_ipc::{exit_codes, IpcCommand};
use om_storage::Ledger;

/// Saves an acknowledged buy of 10 INFY that the broker knows as `broker_order_id`.
fn save_acknowledged(ledger: &mut Ledger, broker_order_id: &str, at: DateTime<Utc>) -> Order {
    let mut order = Order::new_draft(
        ACCOUNT,
        PAPER,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        INFY,
        Side::Buy,
        Product::MIS,
        OrderType::Limit,
        Validity::Day,
        10,
        Some(price("1500.00")),
        None,
        None,
        None,
        None,
        at,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut order, None, "Draft", "{}", at)
        .unwrap();
    for event in [
        OrderEvent::BeginRiskCheck,
        OrderEvent::RiskPassedAndDequeued,
        OrderEvent::BrokerAcknowledged {
            broker_order_id: broker_order_id.into(),
            sub_status: None,
        },
    ] {
        let from = order.state;
        order.apply(event, at).unwrap();
        ledger
            .save_order_transition(&mut order, Some(from), "Test", "{}", at)
            .unwrap();
    }
    order
}

#[tokio::test]
async fn an_order_the_broker_lists_again_is_not_settled_by_hand() {
    let mut ledger = ledger();
    let placed = Utc::now() - Duration::days(2);
    let order = save_acknowledged(&mut ledger, "PRIOR-1", placed);
    let rig = Rig::start_with(ledger, |_| {});
    let report = rig.reconcile().await;
    assert_eq!(
        report["unverified_prior_day_orders"],
        serde_json::json!([order.internal_id])
    );

    rig.broker
        .extra_orders
        .lock()
        .unwrap()
        .push(BrokerOrderSnapshot {
            broker_order_id: "PRIOR-1".into(),
            parent_order_id: None,
            tag: None,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::MIS,
            order_type: OrderType::Limit,
            quantity: 10,
            filled_quantity: 0,
            price: Some(price("1500.00")),
            trigger_price: None,
            status: BrokerOrderStatus::Open,
            status_message: None,
            order_timestamp_utc: placed,
        });
    let refused = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: order.internal_id,
            final_filled_qty: 0,
            confirm: true,
            note: "believed to have expired".into(),
        })
        .await;

    assert_eq!(refused.exit_code, exit_codes::BLOCKED);
    assert_eq!(refused.error.unwrap().code, "ORDER_STILL_ON_BROKER");
    let shown = rig
        .send(IpcCommand::OrderShow {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: order.internal_id,
        })
        .await;
    assert_eq!(shown.data.unwrap()["order"]["state"], "Acknowledged");
}
