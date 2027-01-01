//! What must hold for an order whatever arrives, in whatever order.

use chrono::Utc;
use om_domain::{
    Exchange, Money, Order, OrderEvent, OrderRole, OrderSource, OrderType, Price, Product, Side,
    TradingMode, UnknownResolutionSource, Validity,
};
use proptest::prelude::*;

fn price(text: &str) -> Price {
    Price::from_str_exact(text).unwrap()
}

fn draft() -> Order {
    Order::new_draft(
        "ACC",
        TradingMode::Paper,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::MIS,
        OrderType::Limit,
        Validity::Day,
        100,
        Some(price("1500")),
        None,
        None,
        None,
        None,
        Utc::now(),
    )
    .unwrap()
}

fn any_event() -> impl Strategy<Value = OrderEvent> {
    // Mostly the right order number, sometimes another one.
    let id = prop_oneof![4 => Just("B1".to_string()), 1 => Just("B2".to_string())];
    let filled = prop_oneof![Just(0u64), Just(100), 1u64..160];
    prop_oneof![
        Just(OrderEvent::BeginRiskCheck),
        Just(OrderEvent::DiscardDraft),
        Just(OrderEvent::RiskBlocked { reason: "r".into() }),
        Just(OrderEvent::RiskPassedAndDequeued),
        id.clone()
            .prop_map(|broker_order_id| OrderEvent::BrokerAcknowledged {
                broker_order_id,
                sub_status: None
            }),
        Just(OrderEvent::BrokerSyncRejected {
            plain_reason: "r".into(),
            raw_reason: "r".into()
        }),
        Just(OrderEvent::SubmissionAmbiguous),
        Just(OrderEvent::EscalateUnknownTimeout),
        Just(OrderEvent::ResolveUnknownNotFilled {
            resolution: UnknownResolutionSource::EodSettlementAbsent
        }),
        Just(OrderEvent::RequestCancel),
        Just(OrderEvent::CancelRejected { reason: "r".into() }),
        (1u64..160).prop_map(|qty| OrderEvent::RequestReplace {
            new_price: Some(price("1501")),
            new_trigger_price: None,
            new_qty: Some(qty),
            new_terms: None,
            reserved_exposure: Money::ZERO,
            max_modifications: 25,
        }),
        (1u64..160).prop_map(|qty| OrderEvent::ReplaceAccepted {
            price: Some(price("1501")),
            trigger_price: None,
            qty
        }),
        Just(OrderEvent::ReplaceRejected { reason: "r".into() }),
        (id.clone(), filled.clone()).prop_map(|(broker_order_id, cumulative_filled)| {
            OrderEvent::TradeFill {
                broker_order_id,
                cumulative_filled,
            }
        }),
        proptest::option::of(id.clone()).prop_map(|broker_order_id| OrderEvent::ClosedZeroFill {
            broker_order_id,
            plain_reason: "r".into(),
            raw_reason: None
        }),
        (id, filled).prop_map(|(broker_order_id, cumulative_filled)| {
            OrderEvent::ClosedPartialCancelled {
                broker_order_id,
                cumulative_filled,
                reason: "r".into(),
            }
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(4_000) })]

    #[test]
    fn no_sequence_of_events_breaks_an_order(
        // Half the runs start at the broker, where most of the rules are.
        submitted in any::<bool>(),
        events in proptest::collection::vec(any_event(), 1..24),
    ) {
        let mut order = draft();
        if submitted {
            order.apply(OrderEvent::BeginRiskCheck, Utc::now()).unwrap();
            order.apply(OrderEvent::RiskPassedAndDequeued, Utc::now()).unwrap();
        }
        for event in events {
            let before = order.clone();
            let result = order.apply(event.clone(), Utc::now());
            let context = format!("{event:?} on {before:?} gave {result:?}");

            prop_assert!(order.filled_quantity >= before.filled_quantity, "lost a fill: {context}");
            prop_assert!(
                order.filled_quantity <= before.effective_max_quantity().max(before.quantity),
                "filled more than was ordered: {context}"
            );
            if result.is_err() {
                prop_assert_eq!(&order, &before, "a refused event left a mark: {}", context);
            }
            if before.state.is_terminal() {
                prop_assert_eq!(order.state, before.state, "a closed order reopened: {}", context);
                prop_assert_eq!(order.filled_quantity, before.filled_quantity, "{}", context);
            }
            if before.broker_order_id.is_some() {
                prop_assert_eq!(
                    &order.broker_order_id, &before.broker_order_id,
                    "changed its broker order number: {}", context
                );
            }
            if order.state.is_terminal() {
                prop_assert_eq!(order.max_remaining_quantity(), 0, "{}", context);
            }
        }
    }
}
