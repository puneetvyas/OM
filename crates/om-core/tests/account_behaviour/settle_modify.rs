//! When the service tells a client that a modify with a lost reply is over.

use super::modify_news::quiet;
use super::order_terms::{modify, order, resting_order};
use super::support::{ledger, price, FaultyBroker, Rig, ACCOUNT, PAPER};
use om_broker::{BrokerAdapter, BrokerTradeSnapshot, UnsupportedBrokerRow};
use om_domain::BrokerOrderSnapshot;
use om_ipc::{exit_codes, IpcCommand, IpcResponse};
use om_risk::PaperFault;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use uuid::Uuid;

async fn settle(rig: &Rig, internal_id: Uuid, sent_version: u64) -> IpcResponse {
    rig.send(IpcCommand::OrderSettleModify {
        account_id: ACCOUNT.into(),
        mode: PAPER,
        internal_id,
        sent_version,
    })
    .await
}

/// Sends a change to 1480 whose reply is lost, and returns the version it was sent against.
async fn lose_reply(rig: &Rig, id: Uuid, fault: PaperFault) -> u64 {
    let version = order(rig, id).await["version"].as_u64().unwrap();
    rig.broker.paper.inject_modify_fault(fault);
    let reply = rig
        .send(modify(id, |p| {
            p.new_price = Some(price("1480.00"));
            p.expected_version = Some(version);
        }))
        .await;
    assert_eq!(reply.exit_code, exit_codes::UNKNOWN_ORDER, "{reply:?}");
    version
}

fn unsupported_row() -> UnsupportedBrokerRow {
    UnsupportedBrokerRow {
        index: 0,
        identifier: Some("ROW-1".into()),
        reason: "unsupported product CO".into(),
        raw_json: Value::Null,
    }
}

fn settled(reply: &IpcResponse) -> (bool, &Value) {
    let data = reply.data.as_ref().unwrap_or_else(|| panic!("{reply:?}"));
    (data["settled"].as_bool().unwrap(), &data["order"])
}

#[tokio::test]
async fn a_modify_the_broker_shows_is_settled() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let fault = PaperFault::AmbiguousAcceptedOnExchange("lost".into());
    let version = lose_reply(&rig, id, fault).await;
    let reply = settle(&rig, id, version).await;
    let (over, order) = settled(&reply);
    assert!(over, "{reply:?}");
    assert_eq!(order["price"], "1480.00");
}

#[tokio::test]
async fn a_modify_the_broker_does_not_show_yet_stays_unknown() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let fault = PaperFault::AmbiguousLostInTransit("lost".into());
    let version = lose_reply(&rig, id, fault).await;
    let reply = settle(&rig, id, version).await;
    assert!(!settled(&reply).0, "{reply:?}");
}

#[tokio::test]
async fn a_modify_of_an_order_the_broker_does_not_list_stays_unknown() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let before = order(&rig, id).await;
    rig.broker.lagging_reads.store(2, Ordering::Relaxed);
    let reply = settle(&rig, id, before["version"].as_u64().unwrap()).await;
    assert!(!settled(&reply).0, "{reply:?}");
    assert_eq!(order(&rig, id).await["version"], before["version"]);
}

/// Makes the next reconciliation find a position difference, so that it reads everything twice.
/// `between` runs after the first read.
async fn read_twice(rig: &Rig, between: impl FnOnce(&FaultyBroker) + Send + 'static) {
    rig.place(|p| p.price = Some(price("1510.00"))).await;
    quiet().await;
    *rig.broker.positions.lock().unwrap() = Some(Vec::new());
    let broker = Arc::clone(&rig.broker);
    rig.after_position_read(move || between(&broker));
}

#[tokio::test]
async fn an_order_that_only_the_first_of_two_reads_lists_stays_unknown() {
    // OM does not use a second read that has a position row it cannot read.
    for second_read_is_used in [true, false] {
        let rig = Rig::start();
        let id = resting_order(&rig).await;
        read_twice(&rig, move |broker| {
            broker.lagging_reads.store(1, Ordering::Relaxed);
            if !second_read_is_used {
                let mut positions = broker.extra_unsupported_positions.lock().unwrap();
                positions.push(unsupported_row());
            }
        })
        .await;
        let version = order(&rig, id).await["version"].as_u64().unwrap();
        let reply = settle(&rig, id, version).await;
        assert!(!settled(&reply).0, "{second_read_is_used} {reply:?}");
    }
}

#[tokio::test]
async fn a_row_that_cannot_be_read_in_the_second_read_settles_nothing() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    read_twice(&rig, |broker| {
        let mut orders = broker.extra_unsupported_orders.lock().unwrap();
        orders.push(unsupported_row());
    })
    .await;
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    let reply = settle(&rig, id, version).await;
    assert!(!settled(&reply).0, "{reply:?}");
}

/// The first read lists a trade that the order's own row does not show yet, so it cannot be
/// recorded. The second read shows both, and everything is saved.
#[tokio::test]
async fn a_fault_in_the_first_read_counts_even_if_the_second_read_is_clean() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let mut row = rig.broker.paper.fetch_orders().unwrap().items.remove(0);
    row.filled_quantity = 3;
    let trade = trade_of(&row, 3);
    read_twice(&rig, |broker| broker.extra_orders.lock().unwrap().push(row)).await;
    rig.broker.extra_trades.lock().unwrap().push(trade);
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    let reply = settle(&rig, id, version).await;
    let (over, order) = settled(&reply);
    assert!(!over, "{reply:?}");
    assert_eq!(order["filled_quantity"], 3);

    let reply = settle(&rig, id, version).await;
    assert!(settled(&reply).0, "a later clean one settles it: {reply:?}");
}

/// The row may be about any order, so nobody judges which. It need not be this one.
#[tokio::test]
async fn an_order_or_trade_row_that_cannot_be_read_settles_nothing() {
    for is_trade in [false, true] {
        let rig = Rig::start();
        let id = resting_order(&rig).await;
        quiet().await;
        let version = order(&rig, id).await["version"].as_u64().unwrap();
        let rows = if is_trade {
            &rig.broker.extra_unsupported_trades
        } else {
            &rig.broker.extra_unsupported_orders
        };
        rows.lock().unwrap().push(unsupported_row());
        let reply = settle(&rig, id, version).await;
        assert!(!settled(&reply).0, "trade: {is_trade} {reply:?}");

        rows.lock().unwrap().clear();
        let reply = settle(&rig, id, version).await;
        assert!(settled(&reply).0, "trade: {is_trade} {reply:?}");
    }
}

#[tokio::test]
async fn a_read_that_fails_settles_nothing_even_if_reconciliation_goes_on() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    rig.broker.fail_margins.store(true, Ordering::Relaxed);
    let reply = settle(&rig, id, version).await;
    assert!(!settled(&reply).0, "{reply:?}");
}

/// The ledger row is then older than what the broker said, so it must not be shown as settled.
#[tokio::test]
async fn a_fill_that_cannot_be_saved_settles_nothing() {
    for told_by_update in [false, true] {
        let ledger = ledger();
        let lose_fills = "CREATE TRIGGER lose_fills BEFORE UPDATE ON orders
             WHEN NEW.filled_quantity > 0
             BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;";
        ledger.connection().execute_batch(lose_fills).unwrap();
        let rig = Rig::start_with(ledger, |_| {});
        let id = resting_order(&rig).await;
        quiet().await;
        let before = order(&rig, id).await;
        let mut row = rig.broker.paper.fetch_orders().unwrap().items.remove(0);
        row.filled_quantity = 3;
        if told_by_update {
            let hub = Arc::clone(&rig.hub);
            rig.after_position_read(move || hub.push_order_postback(row));
        } else {
            rig.broker.extra_orders.lock().unwrap().push(row);
        }
        let reply = settle(&rig, id, before["version"].as_u64().unwrap()).await;
        assert!(!settled(&reply).0, "{told_by_update} {reply:?}");
        assert_eq!(order(&rig, id).await["version"], before["version"]);
    }
}

fn trade_of(row: &BrokerOrderSnapshot, quantity: u64) -> BrokerTradeSnapshot {
    BrokerTradeSnapshot {
        broker_order_id: row.broker_order_id.clone(),
        broker_trade_id: "T-1".into(),
        exchange: row.exchange,
        tradingsymbol: row.tradingsymbol.clone(),
        side: row.side,
        product: row.product,
        quantity,
        average_price: price("1490.00"),
        fill_timestamp_utc: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn a_trade_that_cannot_be_saved_settles_nothing() {
    let ledger = ledger();
    let lose_trades = "CREATE TRIGGER lose_trades BEFORE INSERT ON fills
         BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;";
    ledger.connection().execute_batch(lose_trades).unwrap();
    let rig = Rig::start_with(ledger, |_| {});
    let id = resting_order(&rig).await;
    quiet().await;
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    let mut row = rig.broker.paper.fetch_orders().unwrap().items.remove(0);
    row.filled_quantity = 3;
    let trade = trade_of(&row, 3);
    rig.broker.extra_trades.lock().unwrap().push(trade);
    rig.broker.extra_orders.lock().unwrap().push(row);
    let reply = settle(&rig, id, version).await;
    assert!(!settled(&reply).0, "{reply:?}");
}

#[tokio::test]
async fn a_modify_that_never_arrived_is_withdrawn_and_refused_if_it_arrives_late() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    let reply = settle(&rig, id, version).await;
    let (over, withdrawn) = settled(&reply);
    assert!(over, "{reply:?}");
    assert!(withdrawn["version"].as_u64() > Some(version));

    let late = rig
        .send(modify(id, |p| {
            p.new_price = Some(price("1480.00"));
            p.expected_version = Some(version);
        }))
        .await;
    assert_eq!(late.error.unwrap().code, "ORDER_CHANGED");
    assert_eq!(order(&rig, id).await["price"], "1490.00");
}

#[tokio::test]
async fn a_modify_of_an_order_that_has_ended_is_settled() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let fault = PaperFault::AmbiguousLostInTransit("lost".into());
    let version = lose_reply(&rig, id, fault).await;
    rig.halt().await;
    let reply = settle(&rig, id, version).await;
    let (over, order) = settled(&reply);
    assert!(over, "{reply:?}");
    assert_eq!(order["state"], "NotFilled");
}

#[tokio::test]
async fn nothing_is_settled_without_the_broker_or_for_a_version_that_never_was() {
    let rig = Rig::start();
    let id = resting_order(&rig).await;
    let version = order(&rig, id).await["version"].as_u64().unwrap();
    let future = settle(&rig, id, version + 1).await;
    assert_eq!(future.error.unwrap().code, "ORDER_VERSION_UNKNOWN");
    rig.broker.fail_orders.store(true, Ordering::Relaxed);
    let offline = settle(&rig, id, version).await;
    assert_eq!(offline.error.unwrap().code, "RECONCILE_FAILED");
}
