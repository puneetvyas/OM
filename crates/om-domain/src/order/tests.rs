use super::*;

#[test]
fn accepted_replace_applies_the_requested_order_type() {
    let now = Utc::now();
    let mut order = sample_limit_order();
    let (qty, limit) = (order.quantity, order.price);
    for event in [
        OrderEvent::BeginRiskCheck,
        OrderEvent::RiskPassedAndDequeued,
        OrderEvent::BrokerAcknowledged {
            broker_order_id: "B1".into(),
            sub_status: None,
        },
        OrderEvent::RequestReplace {
            new_price: limit,
            new_trigger_price: limit,
            new_qty: Some(qty),
            new_terms: Some(ReplaceTerms {
                order_type: OrderType::StopLossLimit,
                validity: Validity::Ioc,
                market_protection: None,
            }),
            reserved_exposure: Money::ZERO,
            max_modifications: 25,
        },
    ] {
        order.apply(event, now).unwrap();
    }
    order
        .apply(
            OrderEvent::ReplaceAccepted {
                price: limit,
                trigger_price: limit,
                qty,
            },
            now,
        )
        .unwrap();
    assert_eq!(order.order_type, OrderType::StopLossLimit);
    assert_eq!(order.validity, Validity::Ioc);
}

#[test]
fn replace_prices_are_checked_against_the_requested_order_type() {
    use OrderType::{Limit, Market, StopLossLimit, StopLossMarket};
    let now = Utc::now();
    let p = Some(Price::from_str_exact("1500.00").unwrap());
    // (from, its trigger, to, requested price, requested trigger, valid)
    for (from, old_trigger, to, price, trigger, valid) in [
        (Limit, None, StopLossLimit, p, None, false),
        (Limit, None, StopLossLimit, p, p, true),
        (Limit, None, StopLossMarket, None, None, false),
        (Limit, None, Limit, None, None, false),
        (Limit, None, Market, None, None, true),
        (StopLossLimit, p, Limit, None, None, false),
        (StopLossLimit, p, Limit, p, None, true),
        (StopLossLimit, p, StopLossMarket, None, p, true),
    ] {
        let mut order = sample_limit_order();
        order.order_type = from;
        order.trigger_price = old_trigger;
        order.state = OrderState::Acknowledged;
        let before = order.clone();
        let result = order.apply(
            OrderEvent::RequestReplace {
                new_price: price,
                new_trigger_price: trigger,
                new_qty: None,
                new_terms: Some(ReplaceTerms {
                    order_type: to,
                    validity: Validity::Day,
                    market_protection: None,
                }),
                reserved_exposure: Money::ZERO,
                max_modifications: 25,
            },
            now,
        );
        assert_eq!(result.is_ok(), valid, "{from:?} to {to:?}: {result:?}");
        if !valid {
            assert_eq!(order, before);
        }
    }
}

fn sample_limit_order() -> Order {
    Order::new_draft(
        "acc-1",
        TradingMode::Paper,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        100,
        Some(Price::from_str_exact("1500.00").unwrap()),
        None,
        None,
        Some("req-001".into()),
        None,
        Utc::now(),
    )
    .unwrap()
}

fn order_in_state(target: OrderState) -> Order {
    let now = Utc::now();
    let mut o = sample_limit_order();
    match target {
        OrderState::Draft => {}
        OrderState::RiskCheck => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        }
        OrderState::Submitting => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        }
        OrderState::Unknown { escalated: false } => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
            o.apply(OrderEvent::SubmissionAmbiguous, now).unwrap();
        }
        OrderState::Unknown { escalated: true } => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
            o.apply(OrderEvent::SubmissionAmbiguous, now).unwrap();
            o.apply(OrderEvent::EscalateUnknownTimeout, now).unwrap();
        }
        OrderState::Acknowledged => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
            o.apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "B-1".into(),
                    sub_status: Some("OPEN".into()),
                },
                now,
            )
            .unwrap();
        }
        OrderState::PartiallyFilled => {
            o = order_in_state(OrderState::Acknowledged);
            o.apply(
                OrderEvent::TradeFill {
                    broker_order_id: "B-1".into(),
                    cumulative_filled: 40,
                },
                now,
            )
            .unwrap();
        }
        OrderState::Filled => {
            o = order_in_state(OrderState::Acknowledged);
            o.apply(
                OrderEvent::TradeFill {
                    broker_order_id: "B-1".into(),
                    cumulative_filled: 100,
                },
                now,
            )
            .unwrap();
        }
        OrderState::PartiallyCancelled => {
            o = order_in_state(OrderState::PartiallyFilled);
            o.apply(
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id: "B-1".into(),
                    cumulative_filled: 40,
                    reason: "cancelled rem".into(),
                },
                now,
            )
            .unwrap();
        }
        OrderState::Blocked => {
            o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            o.apply(
                OrderEvent::RiskBlocked {
                    reason: "RSK-1".into(),
                },
                now,
            )
            .unwrap();
        }
        OrderState::NotFilled => {
            o = order_in_state(OrderState::Acknowledged);
            o.apply(
                OrderEvent::ClosedZeroFill {
                    broker_order_id: Some("B-1".into()),
                    plain_reason: "cancelled".into(),
                    raw_reason: None,
                },
                now,
            )
            .unwrap();
        }
    }
    assert_eq!(o.state, target);
    o
}

#[test]
fn draft_validation_rejects_zero_qty_and_missing_prices() {
    let now = Utc::now();
    // qty == 0
    assert!(matches!(
        Order::new_draft(
            "a",
            TradingMode::Paper,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            1,
            Side::Buy,
            Product::CNC,
            OrderType::Limit,
            Validity::Day,
            0,
            Some(Price::from_str_exact("100").unwrap()),
            None,
            None,
            None,
            None,
            now
        ),
        Err(TransitionError::InvalidDraft(_))
    ));
    // StopLossLimit missing price & trigger
    assert!(matches!(
        Order::new_draft(
            "a",
            TradingMode::Paper,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            1,
            Side::Buy,
            Product::CNC,
            OrderType::StopLossLimit,
            Validity::Day,
            10,
            None,
            None,
            None,
            None,
            None,
            now
        ),
        Err(TransitionError::InvalidDraft(_))
    ));
    // StopLossMarket missing trigger
    assert!(matches!(
        Order::new_draft(
            "a",
            TradingMode::Paper,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            1,
            Side::Buy,
            Product::MIS,
            OrderType::StopLossMarket,
            Validity::Day,
            10,
            None,
            None,
            Some(MarketProtection::Auto),
            None,
            None,
            now
        ),
        Err(TransitionError::InvalidDraft(_))
    ));
    // Market missing protection
    assert_eq!(
        Order::new_draft(
            "a",
            TradingMode::Paper,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            1,
            Side::Buy,
            Product::MIS,
            OrderType::Market,
            Validity::Day,
            10,
            None,
            None,
            None,
            None,
            None,
            now
        )
        .unwrap_err(),
        TransitionError::MissingMarketProtection
    );
}

#[test]
fn late_ack_on_dead_order_returns_anomaly_not_stale() {
    let now = Utc::now();
    let mut o = order_in_state(OrderState::Unknown { escalated: true });
    o.apply(
        OrderEvent::ResolveUnknownNotFilled {
            resolution: UnknownResolutionSource::OperatorConfirmedDead {
                operator_note: "not in kite".into(),
            },
        },
        now,
    )
    .unwrap();
    assert_eq!(o.state, OrderState::NotFilled);

    let outcome = o
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "LATE-999".into(),
                sub_status: Some("OPEN".into()),
            },
            now,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        TransitionOutcome::AnomalyRequireHalt { .. }
    ));
}

#[test]
fn zero_fill_close_accepted_from_submitting_and_unknown() {
    let now = Utc::now();
    for start in [
        OrderState::Submitting,
        OrderState::Unknown { escalated: false },
        OrderState::Unknown { escalated: true },
    ] {
        let mut o = order_in_state(start);
        o.apply(
            OrderEvent::ClosedZeroFill {
                broker_order_id: Some("B-IOC".into()),
                plain_reason: "IOC expired".into(),
                raw_reason: Some("CANCELLED".into()),
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::NotFilled);
        // Late HTTP 200 ACK with the SAME bound broker_order_id is an ordinary race -> IgnoredStale!
        assert_eq!(
            o.apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "B-IOC".into(),
                    sub_status: None,
                },
                now,
            )
            .unwrap(),
            TransitionOutcome::IgnoredStale
        );
        // Different broker_order_id MUST still trigger AnomalyRequireHalt!
        let mismatch = o
            .apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "B-DIFFERENT".into(),
                    sub_status: None,
                },
                now,
            )
            .unwrap();
        assert!(matches!(
            mismatch,
            TransitionOutcome::AnomalyRequireHalt { .. }
        ));
    }
}

#[test]
fn mismatched_close_cannot_kill_live_order() {
    let now = Utc::now();
    let mut o = order_in_state(OrderState::Acknowledged); // bound to B-1
    let res1 = o
        .apply(
            OrderEvent::ClosedZeroFill {
                broker_order_id: Some("OTHER".into()),
                plain_reason: "wrong order".into(),
                raw_reason: None,
            },
            now,
        )
        .unwrap();
    assert!(matches!(res1, TransitionOutcome::AnomalyRequireHalt { .. }));
    assert_eq!(o.state, OrderState::Acknowledged);
    assert_eq!(o.broker_order_id.as_deref(), Some("B-1"));

    let res2 = o
        .apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "OTHER".into(),
                cumulative_filled: 20,
                reason: "wrong order".into(),
            },
            now,
        )
        .unwrap();
    assert!(matches!(res2, TransitionOutcome::AnomalyRequireHalt { .. }));
    assert_eq!(o.state, OrderState::Acknowledged);
    assert_eq!(o.broker_order_id.as_deref(), Some("B-1"));
    assert_eq!(o.filled_quantity, 0);
}

#[test]
fn fills_racing_with_qty_increase_replace() {
    let now = Utc::now();
    // Case A: 100 fills while replace 100 -> 120 is in flight -> stays PartiallyFilled until verdict!
    let mut o = order_in_state(OrderState::Acknowledged);
    o.apply(
        OrderEvent::RequestReplace {
            new_price: Some(Price::from_str_exact("1505").unwrap()),
            new_trigger_price: None,
            new_qty: Some(120),
            new_terms: None,
            reserved_exposure: Money::from_str_exact("180600").unwrap(),
            max_modifications: 25,
        },
        now,
    )
    .unwrap();
    o.apply(
        OrderEvent::TradeFill {
            broker_order_id: "B-1".into(),
            cumulative_filled: 100,
        },
        now,
    )
    .unwrap();
    assert_eq!(o.state, OrderState::PartiallyFilled);
    // Remaining_quantity is 0 against old qty, while max_remaining_quantity exposes the 20 at risk!
    assert_eq!(o.remaining_quantity(), 0);
    assert_eq!(o.max_remaining_quantity(), 20);

    // If replace is accepted -> qty becomes 120, remaining 20!
    let mut o_acc = o.clone();
    o_acc
        .apply(
            OrderEvent::ReplaceAccepted {
                price: Some(Price::from_str_exact("1505").unwrap()),
                trigger_price: None,
                qty: 120,
            },
            now,
        )
        .unwrap();
    assert_eq!(o_acc.state, OrderState::PartiallyFilled);
    assert_eq!(o_acc.quantity, 120);
    assert_eq!(o_acc.remaining_quantity(), 20);
    assert_eq!(o_acc.max_remaining_quantity(), 20);

    // If replace is rejected -> 100/100 now promotes cleanly to terminal Filled (0 remaining)!
    o.apply(
        OrderEvent::ReplaceRejected {
            reason: "already filled".into(),
        },
        now,
    )
    .unwrap();
    assert_eq!(o.state, OrderState::Filled);
    assert_eq!(o.max_remaining_quantity(), 0);

    // 100 -> PendingReplace(120) -> ClosedPartialCancelled(110) must reconcile quantity to 120!
    let mut o_pc = order_in_state(OrderState::Acknowledged);
    o_pc.apply(
        OrderEvent::RequestReplace {
            new_price: None,
            new_trigger_price: None,
            new_qty: Some(120),
            new_terms: None,
            reserved_exposure: Money::from_str_exact("180000").unwrap(),
            max_modifications: 25,
        },
        now,
    )
    .unwrap();
    o_pc.apply(
        OrderEvent::ClosedPartialCancelled {
            broker_order_id: "B-1".into(),
            cumulative_filled: 110,
            reason: "broker cancelled remainder".into(),
        },
        now,
    )
    .unwrap();
    assert_eq!(o_pc.state, OrderState::PartiallyCancelled);
    assert_eq!(o_pc.quantity, 120);
    assert_eq!(o_pc.filled_quantity, 110);
    assert!(o_pc.filled_quantity < o_pc.quantity);
    assert_eq!(o_pc.max_remaining_quantity(), 0);

    // R5 boundary: 100 -> PendingReplace(120) -> ClosedPartialCancelled(exactly 100) must also promote qty to 120!
    let mut o_pc_exact = order_in_state(OrderState::Acknowledged);
    o_pc_exact
        .apply(
            OrderEvent::RequestReplace {
                new_price: None,
                new_trigger_price: None,
                new_qty: Some(120),
                new_terms: None,
                reserved_exposure: Money::from_str_exact("180000").unwrap(),
                max_modifications: 25,
            },
            now,
        )
        .unwrap();
    o_pc_exact
        .apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "B-1".into(),
                cumulative_filled: 100,
                reason: "cancelled remaining 20".into(),
            },
            now,
        )
        .unwrap();
    assert_eq!(o_pc_exact.state, OrderState::PartiallyCancelled);
    assert_eq!(o_pc_exact.quantity, 120);
    assert_eq!(o_pc_exact.filled_quantity, 100);
    assert!(o_pc_exact.filled_quantity < o_pc_exact.quantity);

    // 100 -> PendingReplace(120) -> TradeFill(100) -> stale ClosedPartialCancelled(90)
    // MUST NOT terminalize into invalid 100/100 PartiallyCancelled; must return AnomalyRequireHalt!
    let mut o_stale_pc = order_in_state(OrderState::Acknowledged);
    o_stale_pc
        .apply(
            OrderEvent::RequestReplace {
                new_price: None,
                new_trigger_price: None,
                new_qty: Some(120),
                new_terms: None,
                reserved_exposure: Money::from_str_exact("180000").unwrap(),
                max_modifications: 25,
            },
            now,
        )
        .unwrap();
    o_stale_pc
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-1".into(),
                cumulative_filled: 100,
            },
            now,
        )
        .unwrap();
    let r6_outcome = o_stale_pc
        .apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "B-1".into(),
                cumulative_filled: 90,
                reason: "stale partial cancel".into(),
            },
            now,
        )
        .unwrap();
    assert!(matches!(
        r6_outcome,
        TransitionOutcome::AnomalyRequireHalt { .. }
    ));
    assert_eq!(o_stale_pc.state, OrderState::PartiallyFilled);
    assert_eq!(o_stale_pc.quantity, 100);
    assert_eq!(o_stale_pc.filled_quantity, 100);
    assert!(o_stale_pc.in_flight.pending_replace.is_some());

    // Also reject contradictory stale ClosedPartialCancelled without a pending replace (60 filled, cancel says 40).
    let mut o_stale_no_rep = order_in_state(OrderState::Acknowledged);
    o_stale_no_rep
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-1".into(),
                cumulative_filled: 60,
            },
            now,
        )
        .unwrap();
    let r6_no_rep = o_stale_no_rep
        .apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "B-1".into(),
                cumulative_filled: 40,
                reason: "stale close".into(),
            },
            now,
        )
        .unwrap();
    assert!(matches!(
        r6_no_rep,
        TransitionOutcome::AnomalyRequireHalt { .. }
    ));
    assert_eq!(o_stale_no_rep.state, OrderState::PartiallyFilled);
    assert_eq!(o_stale_no_rep.filled_quantity, 60);

    // Case B: Fill of 110 arrives BEFORE ReplaceAccepted for 100 -> 120!
    let mut o2 = order_in_state(OrderState::Acknowledged);
    o2.apply(
        OrderEvent::RequestReplace {
            new_price: None,
            new_trigger_price: None,
            new_qty: Some(120),
            new_terms: None,
            reserved_exposure: Money::from_str_exact("180000").unwrap(),
            max_modifications: 25,
        },
        now,
    )
    .unwrap();
    o2.apply(
        OrderEvent::TradeFill {
            broker_order_id: "B-1".into(),
            cumulative_filled: 110,
        },
        now,
    )
    .unwrap();
    assert_eq!(o2.state, OrderState::PartiallyFilled);
    assert_eq!(o2.quantity, 120);
    assert_eq!(o2.filled_quantity, 110);
}

#[test]
fn cancel_rejected_and_orthogonal_pending_ops() {
    let now = Utc::now();
    let mut o = order_in_state(OrderState::Acknowledged);
    // Sequence: modify -> cancel -> ReplaceAccepted -> pending_cancel MUST remain true!
    o.apply(
        OrderEvent::RequestReplace {
            new_price: Some(Price::from_str_exact("1510").unwrap()),
            new_trigger_price: None,
            new_qty: Some(100),
            new_terms: None,
            reserved_exposure: Money::from_str_exact("151000").unwrap(),
            max_modifications: 25,
        },
        now,
    )
    .unwrap();
    o.apply(OrderEvent::RequestCancel, now).unwrap();
    assert!(o.in_flight.pending_cancel);
    assert!(o.in_flight.pending_replace.is_some());

    o.apply(
        OrderEvent::ReplaceAccepted {
            price: Some(Price::from_str_exact("1510").unwrap()),
            trigger_price: None,
            qty: 100,
        },
        now,
    )
    .unwrap();
    // pending_replace cleared, pending_cancel STILL true!
    assert!(o.in_flight.pending_replace.is_none());
    assert!(o.in_flight.pending_cancel);

    // New modify MUST be blocked while cancel is in flight!
    assert_eq!(
        o.apply(
            OrderEvent::RequestReplace {
                new_price: Some(Price::from_str_exact("1520").unwrap()),
                new_trigger_price: None,
                new_qty: Some(100),
                new_terms: None,
                reserved_exposure: Money::from_str_exact("152000").unwrap(),
                max_modifications: 25,
            },
            now,
        ),
        Err(TransitionError::PendingOpActive("PendingCancel"))
    );

    // CancelRejected clears pending_cancel so retry cancel or modify works!
    o.apply(
        OrderEvent::CancelRejected {
            reason: "transient RMS timeout".into(),
        },
        now,
    )
    .unwrap();
    assert!(!o.in_flight.pending_cancel);
    o.apply(OrderEvent::RequestCancel, now).unwrap();
    assert!(o.in_flight.pending_cancel);
}

#[test]
fn duplicate_final_fill_returns_ignored_stale() {
    let now = Utc::now();
    let mut o = order_in_state(OrderState::Filled);
    let out = o
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-1".into(),
                cumulative_filled: 100,
            },
            now,
        )
        .unwrap();
    assert_eq!(out, TransitionOutcome::IgnoredStale);

    // Over-fill on terminal Filled MUST raise AnomalyRequireHalt!
    let bad = o
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-1".into(),
                cumulative_filled: 110,
            },
            now,
        )
        .unwrap();
    assert!(matches!(bad, TransitionOutcome::AnomalyRequireHalt { .. }));
}

#[test]
fn replace_accepted_validates_price_qty_and_trigger() {
    let now = Utc::now();
    let mut sl = Order::new_draft(
        "acc-1",
        TradingMode::Paper,
        OrderSource::Ui,
        OrderRole::ExitOrStop,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Sell,
        Product::CNC,
        OrderType::StopLossLimit,
        Validity::Day,
        100,
        Some(Price::from_str_exact("1450").unwrap()),
        Some(Price::from_str_exact("1455").unwrap()),
        None,
        None,
        None,
        now,
    )
    .unwrap();
    sl.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    sl.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
    sl.apply(
        OrderEvent::BrokerAcknowledged {
            broker_order_id: "SL-1".into(),
            sub_status: Some("TRIGGER PENDING".into()),
        },
        now,
    )
    .unwrap();
    sl.apply(
        OrderEvent::RequestReplace {
            new_price: Some(Price::from_str_exact("1460").unwrap()),
            new_trigger_price: Some(Price::from_str_exact("1465").unwrap()),
            new_qty: Some(100),
            new_terms: None,
            reserved_exposure: Money::from_str_exact("146000").unwrap(),
            max_modifications: 25,
        },
        now,
    )
    .unwrap();
    // Attempting to erase price or trigger must fail!
    assert!(matches!(
        sl.apply(
            OrderEvent::ReplaceAccepted {
                price: None,
                trigger_price: Some(Price::from_str_exact("1465").unwrap()),
                qty: 100
            },
            now
        ),
        Err(TransitionError::InvalidReplaceParameters(_))
    ));
    // Valid trigger + price update succeeds
    sl.apply(
        OrderEvent::ReplaceAccepted {
            price: Some(Price::from_str_exact("1460").unwrap()),
            trigger_price: Some(Price::from_str_exact("1465").unwrap()),
            qty: 100,
        },
        now,
    )
    .unwrap();
    assert_eq!(
        sl.trigger_price,
        Some(Price::from_str_exact("1465").unwrap())
    );
}

/// Exhaustive State x Event matrix test (11 state variants x 17 events = 187 cells)
/// verifying every legal transition, stale ignore, anomaly halt, and forbidden edge.
#[test]
fn exhaustive_state_by_event_matrix() {
    let now = Utc::now();
    let all_states = [
        OrderState::Draft,
        OrderState::RiskCheck,
        OrderState::Submitting,
        OrderState::Unknown { escalated: false },
        OrderState::Unknown { escalated: true },
        OrderState::Acknowledged,
        OrderState::PartiallyFilled,
        OrderState::Filled,
        OrderState::PartiallyCancelled,
        OrderState::Blocked,
        OrderState::NotFilled,
    ];

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Expect {
        Transitioned,
        Stale,
        Anomaly,
        Err,
    }

    let make_events = || -> Vec<(&'static str, OrderEvent)> {
        vec![
            ("BeginRiskCheck", OrderEvent::BeginRiskCheck),
            ("DiscardDraft", OrderEvent::DiscardDraft),
            (
                "RiskBlocked",
                OrderEvent::RiskBlocked { reason: "r".into() },
            ),
            ("RiskPassedAndDequeued", OrderEvent::RiskPassedAndDequeued),
            (
                "BrokerAcknowledged",
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "B-1".into(),
                    sub_status: Some("OPEN".into()),
                },
            ),
            (
                "BrokerSyncRejected",
                OrderEvent::BrokerSyncRejected {
                    plain_reason: "p".into(),
                    raw_reason: "r".into(),
                },
            ),
            ("SubmissionAmbiguous", OrderEvent::SubmissionAmbiguous),
            ("EscalateUnknownTimeout", OrderEvent::EscalateUnknownTimeout),
            (
                "ResolveUnknownNotFilled",
                OrderEvent::ResolveUnknownNotFilled {
                    resolution: UnknownResolutionSource::EodSettlementAbsent,
                },
            ),
            ("RequestCancel", OrderEvent::RequestCancel),
            (
                "CancelRejected",
                OrderEvent::CancelRejected {
                    reason: "rej".into(),
                },
            ),
            (
                "RequestReplace",
                OrderEvent::RequestReplace {
                    new_price: Some(Price::from_str_exact("1505").unwrap()),
                    new_trigger_price: None,
                    new_qty: Some(100),
                    new_terms: None,
                    reserved_exposure: Money::from_str_exact("150500").unwrap(),
                    max_modifications: 25,
                },
            ),
            (
                "ReplaceAccepted",
                OrderEvent::ReplaceAccepted {
                    price: Some(Price::from_str_exact("1505").unwrap()),
                    trigger_price: None,
                    qty: 100,
                },
            ),
            (
                "ReplaceRejected",
                OrderEvent::ReplaceRejected {
                    reason: "rej".into(),
                },
            ),
            (
                "TradeFill(40)",
                OrderEvent::TradeFill {
                    broker_order_id: "B-1".into(),
                    cumulative_filled: 40,
                },
            ),
            (
                "ClosedZeroFill",
                OrderEvent::ClosedZeroFill {
                    broker_order_id: Some("B-1".into()),
                    plain_reason: "c".into(),
                    raw_reason: None,
                },
            ),
            (
                "ClosedPartialCancelled(40)",
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id: "B-1".into(),
                    cumulative_filled: 40,
                    reason: "ioc".into(),
                },
            ),
        ]
    };

    let expected = |state: OrderState, ev: &str| -> Expect {
        use OrderState::*;
        match (state, ev) {
            (Draft, "BeginRiskCheck" | "DiscardDraft") => Expect::Transitioned,
            (RiskCheck, "RiskBlocked" | "RiskPassedAndDequeued") => Expect::Transitioned,
            (
                Submitting,
                "BrokerAcknowledged"
                | "BrokerSyncRejected"
                | "SubmissionAmbiguous"
                | "RequestCancel"
                | "TradeFill(40)"
                | "ClosedZeroFill"
                | "ClosedPartialCancelled(40)",
            ) => Expect::Transitioned,
            (Unknown { .. }, "SubmissionAmbiguous") => Expect::Stale,
            (
                Unknown { .. },
                "BrokerAcknowledged"
                | "EscalateUnknownTimeout"
                | "ResolveUnknownNotFilled"
                | "RequestCancel"
                | "TradeFill(40)"
                | "ClosedZeroFill"
                | "ClosedPartialCancelled(40)",
            ) => Expect::Transitioned,
            (Acknowledged, "BrokerAcknowledged" | "SubmissionAmbiguous") => Expect::Stale,
            (
                Acknowledged,
                "RequestCancel"
                | "RequestReplace"
                | "TradeFill(40)"
                | "ClosedZeroFill"
                | "ClosedPartialCancelled(40)",
            ) => Expect::Transitioned,
            (PartiallyFilled, "BrokerAcknowledged" | "SubmissionAmbiguous" | "TradeFill(40)") => {
                Expect::Stale
            }
            (
                PartiallyFilled,
                "RequestCancel" | "RequestReplace" | "ClosedPartialCancelled(40)",
            ) => Expect::Transitioned,
            (
                Filled,
                "BrokerAcknowledged"
                | "SubmissionAmbiguous"
                | "TradeFill(40)"
                | "CancelRejected"
                | "ReplaceAccepted"
                | "ReplaceRejected",
            ) => Expect::Stale,
            (
                PartiallyCancelled,
                "BrokerAcknowledged"
                | "SubmissionAmbiguous"
                | "TradeFill(40)"
                | "ClosedPartialCancelled(40)"
                | "CancelRejected"
                | "ReplaceAccepted"
                | "ReplaceRejected",
            ) => Expect::Stale,
            (Blocked, "BrokerAcknowledged" | "TradeFill(40)" | "ClosedPartialCancelled(40)") => {
                Expect::Anomaly
            }
            // NotFilled here has broker_order_id = Some("B-1"), matching event's "B-1" -> IgnoredStale.
            (
                NotFilled,
                "BrokerAcknowledged"
                | "SubmissionAmbiguous"
                | "ClosedZeroFill"
                | "CancelRejected"
                | "ReplaceAccepted"
                | "ReplaceRejected",
            ) => Expect::Stale,
            (NotFilled, "TradeFill(40)" | "ClosedPartialCancelled(40)") => Expect::Anomaly,
            _ => Expect::Err,
        }
    };

    let mut cells = 0usize;
    for &st in &all_states {
        for (ev_name, ev) in make_events() {
            let mut o = order_in_state(st);
            let actual = match o.apply(ev, now) {
                Ok(TransitionOutcome::Transitioned)
                | Ok(TransitionOutcome::TransitionedFireLatchedCancel) => Expect::Transitioned,
                Ok(TransitionOutcome::IgnoredStale) => Expect::Stale,
                Ok(TransitionOutcome::AnomalyRequireHalt { .. }) => Expect::Anomaly,
                Err(_) => Expect::Err,
            };
            let exp = expected(st, ev_name);
            assert_eq!(
                actual, exp,
                "State={st:?} Event={ev_name}: expected {exp:?}, got {actual:?}"
            );
            cells += 1;
        }
    }
    assert_eq!(cells, 11 * 17);
}
