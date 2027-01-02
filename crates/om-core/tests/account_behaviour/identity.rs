//! Placement identity and reconciliation across retries, restarts and delayed updates.
use super::support::{ledger, price, Rig, ACCOUNT, INFY, PAPER};
use chrono::{DateTime, Duration, Utc};
use om_domain::{
    Exchange, Order, OrderEvent, OrderRole, OrderSource, OrderState, OrderType, Product, Side,
    Validity,
};
use om_ipc::IpcCommand;
use om_storage::Ledger;

fn unknown_order(now: DateTime<Utc>) -> (Ledger, Order) {
    let mut db = ledger();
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
        Some(price("1490")),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    let mut from = None;
    for event in [
        None,
        Some(OrderEvent::BeginRiskCheck),
        Some(OrderEvent::RiskPassedAndDequeued),
        Some(OrderEvent::SubmissionAmbiguous),
    ] {
        if let Some(event) = event {
            order.apply(event, now).unwrap();
        }
        db.save_order_transition(&mut order, from, "fixture", "{}", now)
            .unwrap();
        from = Some(order.state);
    }
    (db, order)
}

#[tokio::test]
async fn replay_compares_original_placement_even_after_modify() {
    let rig = Rig::start();
    let original = |p: &mut om_ipc::PlaceOrderParams| {
        p.request_id = Some("initial".into());
        p.price = Some(price("1490"));
    };
    let first = rig.place(original).await.data.unwrap();
    let id = serde_json::from_value(first["internal_id"].clone()).unwrap();
    let modified = rig
        .send(IpcCommand::OrderModify(Box::new(
            om_ipc::ModifyOrderParams {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                internal_id: id,
                new_order_type: None,
                new_validity: None,
                new_quantity: Some(9),
                new_price: None,
                new_trigger_price: None,
                new_market_protection: None,
                expected_version: None,
                confirm: true,
                confirm_warnings: true,
                override_note: Some("test".into()),
            },
        )))
        .await;
    assert_eq!(modified.exit_code, 0, "{modified:?}");
    let again = rig.place(original).await.data.unwrap();
    assert_eq!(again["internal_id"], first["internal_id"]);
    for change in 0..3 {
        let conflict = rig
            .place(|p| {
                original(p);
                match change {
                    0 => p.quantity = 9,
                    1 => p.role = OrderRole::ExitOrStop,
                    _ => p.planned_stop_price = Some(price("1480")),
                }
            })
            .await;
        assert_eq!(
            conflict.error.map(|e| e.code).as_deref(),
            Some("REQUEST_ID_REUSED")
        );
    }
    assert_eq!(rig.order_count().await, 1);
}

#[tokio::test]
async fn lone_postback_cannot_prove_a_unique_tag_match() {
    let now = Utc::now();
    let (db, order) = unknown_order(now);
    let rig = Rig::start_with(db, |_| {});
    rig.hub.push_order_postback(om_domain::BrokerOrderSnapshot {
        broker_order_id: "unverified".into(),
        parent_order_id: None,
        tag: Some(order.client_tag.as_str().into()),
        exchange: order.exchange,
        tradingsymbol: order.tradingsymbol.clone(),
        side: order.side,
        product: order.product,
        order_type: order.order_type,
        quantity: 10,
        filled_quantity: 0,
        price: order.price,
        trigger_price: None,
        status: om_domain::BrokerOrderStatus::Open,
        status_message: None,
        order_timestamp_utc: now,
    });
    let read = rig
        .send(IpcCommand::OrderShow {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: order.internal_id,
        })
        .await
        .data
        .unwrap();
    let saved: Order = serde_json::from_value(read["order"].clone()).unwrap();
    assert!(
        matches!(saved.state, OrderState::Unknown { .. }),
        "{:?}",
        saved.state
    );
    assert!(saved.broker_order_id.is_none());
}

#[tokio::test]
async fn older_unknown_is_checked_even_after_two_thousand_newer_orders() {
    let now = Utc::now();
    let (mut db, order) = unknown_order(now - Duration::minutes(2));
    for _ in 0..2000 {
        let mut draft = Order::new_draft(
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
            Some(price("1490")),
            None,
            None,
            None,
            None,
            now,
        )
        .unwrap();
        db.save_order_transition(&mut draft, None, "fixture", "{}", now)
            .unwrap();
    }
    let rig = Rig::start_with(db, |_| {});
    let read = rig
        .send(IpcCommand::OrderShow {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: order.internal_id,
        })
        .await
        .data
        .unwrap();
    let saved: Order = serde_json::from_value(read["order"].clone()).unwrap();
    assert_eq!(saved.state, OrderState::Unknown { escalated: true });
}
