use crate::instrument::{Exchange, OrderType, Product, Side};
use crate::money::{Money, Price};
use crate::order::{InFlightOps, Order, OrderState, PendingReplace};
use crate::tag::{ClientTag, OrderRole};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Zerodha Kite Connect order statuses mapped deterministically into OM's 10-state FSM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KiteBrokerStatus {
    Open,
    OpenPending,
    PutOrderReqReceived,
    ValidationPending,
    TriggerPending,
    AmoReqReceived,
    ModifyPending,
    CancelPending,
    Complete,
    Cancelled,
    Rejected,
    Other(String),
}

impl KiteBrokerStatus {
    pub fn from_kite_str(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "OPEN" => Self::Open,
            "OPEN PENDING" => Self::OpenPending,
            "PUT ORDER REQ RECEIVED" => Self::PutOrderReqReceived,
            "VALIDATION PENDING" => Self::ValidationPending,
            "TRIGGER PENDING" => Self::TriggerPending,
            "AMO REQ RECEIVED" => Self::AmoReqReceived,
            "MODIFY PENDING" => Self::ModifyPending,
            "CANCEL PENDING" => Self::CancelPending,
            "COMPLETE" => Self::Complete,
            "CANCELLED" => Self::Cancelled,
            "REJECTED" => Self::Rejected,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedBrokerState {
    pub state: OrderState,
    pub in_flight: InFlightOps,
}

/// Deterministic Kite status -> OM 10-state + overlay mapping (ADR-09, ADR-11, ADR-13).
pub fn map_kite_status(
    status: &KiteBrokerStatus,
    quantity: u64,
    filled_quantity: u64,
) -> MappedBrokerState {
    let base_live = if filled_quantity > 0 && filled_quantity < quantity {
        OrderState::PartiallyFilled
    } else {
        OrderState::Acknowledged
    };

    match status {
        KiteBrokerStatus::Open
        | KiteBrokerStatus::OpenPending
        | KiteBrokerStatus::PutOrderReqReceived
        | KiteBrokerStatus::ValidationPending
        | KiteBrokerStatus::TriggerPending
        | KiteBrokerStatus::AmoReqReceived
        | KiteBrokerStatus::Other(_) => MappedBrokerState {
            state: base_live,
            in_flight: InFlightOps::default(),
        },
        KiteBrokerStatus::ModifyPending => MappedBrokerState {
            state: base_live,
            in_flight: InFlightOps {
                pending_replace: Some(PendingReplace {
                    new_price: None,
                    new_trigger_price: None,
                    new_qty: None,
                    reserved_exposure: Money::ZERO,
                    new_terms: None,
                }),
                pending_cancel: false,
            },
        },
        KiteBrokerStatus::CancelPending => MappedBrokerState {
            state: base_live,
            in_flight: InFlightOps {
                pending_replace: None,
                pending_cancel: true,
            },
        },
        KiteBrokerStatus::Complete => MappedBrokerState {
            state: OrderState::Filled,
            in_flight: InFlightOps::default(),
        },
        // Never discard executed fills on Cancelled OR Rejected!
        KiteBrokerStatus::Cancelled | KiteBrokerStatus::Rejected => {
            let state = if quantity > 0 && filled_quantity >= quantity {
                OrderState::Filled
            } else if filled_quantity > 0 {
                OrderState::PartiallyCancelled
            } else {
                OrderState::NotFilled
            };
            MappedBrokerState {
                state,
                in_flight: InFlightOps::default(),
            }
        }
    }
}

/// Determines whether a resting order is a protective stop-loss that Halt must preserve (STP-1, ADR-13).
///
/// Strictly requires `reduces_position` (AND, never OR): an order that adds risk or sits on a flat
/// book is NEVER treated as protective, even if tagged `OMX`.
pub fn is_protective_stop(
    tag: Option<&ClientTag>,
    order_type: OrderType,
    side: Side,
    net_position_qty: i64,
) -> bool {
    let reduces_position = match side {
        Side::Sell => net_position_qty > 0,
        Side::Buy => net_position_qty < 0,
    };
    if !reduces_position {
        return false;
    }
    let tagged_exit = tag.and_then(|t| t.role()) == Some(OrderRole::ExitOrStop);
    let is_sl_type = matches!(
        order_type,
        OrderType::StopLossLimit | OrderType::StopLossMarket
    );
    tagged_exit || is_sl_type
}

/// Snapshot of a single broker order returned by Kite `GET /orders` or WS postback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerOrderSnapshot {
    pub broker_order_id: String,
    pub parent_order_id: Option<String>,
    pub tag: Option<String>,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub product: Product,
    pub order_type: OrderType,
    pub quantity: u64,
    pub filled_quantity: u64,
    pub price: Option<Price>,
    /// Needed to confirm a trigger-only modify of a stop order whose reply was lost.
    pub trigger_price: Option<Price>,
    pub status: KiteBrokerStatus,
    /// Broker-supplied rejection / cancellation status detail preserved for ORD-13.
    pub status_message: Option<String>,
    pub order_timestamp_utc: DateTime<Utc>,
}

/// 3-Tier Reconciliation Result for an `Unknown` local order (ADR-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileMatch {
    /// Tier 1: Exactly one broker order matched `client_tag` -> safe to auto-bind.
    Tier1Exact { broker_order_id: String },
    /// Tier 2: Multiple broker orders share `client_tag` -> link via parent_order_id or hold.
    Tier2MultiMatch { broker_order_ids: Vec<String> },
    /// Tier 3: Zero tag matches, but tuple/time heuristic found candidates -> NEVER auto-bind!
    Tier3HeuristicCandidates { candidate_order_ids: Vec<String> },
    /// No match found yet; remain in `Unknown` (escalate & hold symbol at 30s).
    Unmatched,
}

/// Runs the 3-Tier Kite `tag` Reconciliation Ladder against broker orders (ADR-10).
///
/// Uses immutable `submitted_utc` (Blocker #7) so 30s escalation never shifts the Tier-3 search window.
pub fn reconcile_unknown_order(
    local: &Order,
    broker_orders: &[BrokerOrderSnapshot],
    already_claimed_broker_ids: &[String],
) -> ReconcileMatch {
    let target_tag = local.client_tag.as_str();

    // Tier 1 & Tier 2: Exact `tag` match.
    let tag_matches: Vec<&BrokerOrderSnapshot> = broker_orders
        .iter()
        .filter(|b| b.tag.as_deref() == Some(target_tag))
        .collect();

    if tag_matches.len() == 1 {
        return ReconcileMatch::Tier1Exact {
            broker_order_id: tag_matches[0].broker_order_id.clone(),
        };
    }
    if tag_matches.len() > 1 {
        return ReconcileMatch::Tier2MultiMatch {
            broker_order_ids: tag_matches
                .into_iter()
                .map(|b| b.broker_order_id.clone())
                .collect(),
        };
    }

    // Tier 3: Heuristic candidate scan anchored to `submitted_utc` (NEVER auto-bind!).
    let anchor_utc = local.submitted_utc.unwrap_or(local.created_utc);
    let window_start = anchor_utc - Duration::seconds(5);
    let candidates: Vec<String> = broker_orders
        .iter()
        .filter(|b| !already_claimed_broker_ids.contains(&b.broker_order_id))
        .filter(|b| {
            b.order_timestamp_utc >= window_start
                && b.exchange == local.exchange
                && b.tradingsymbol == local.tradingsymbol
                && b.side == local.side
                && b.product == local.product
                && b.order_type == local.order_type
                && b.quantity == local.quantity
                && b.price == local.price
        })
        .map(|b| b.broker_order_id.clone())
        .collect();

    if !candidates.is_empty() {
        ReconcileMatch::Tier3HeuristicCandidates {
            candidate_order_ids: candidates,
        }
    } else {
        ReconcileMatch::Unmatched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::Validity;
    use crate::order::{OrderEvent, OrderSource, TradingMode};

    #[test]
    fn maps_cancelled_and_rejected_with_partial_fills_without_losing_fills() {
        assert_eq!(
            map_kite_status(&KiteBrokerStatus::Cancelled, 100, 40).state,
            OrderState::PartiallyCancelled
        );
        assert_eq!(
            map_kite_status(&KiteBrokerStatus::Rejected, 100, 40).state,
            OrderState::PartiallyCancelled
        );
        assert_eq!(
            map_kite_status(&KiteBrokerStatus::Rejected, 100, 100).state,
            OrderState::Filled
        );
        assert_eq!(
            map_kite_status(&KiteBrokerStatus::Rejected, 100, 0).state,
            OrderState::NotFilled
        );
        let pend = map_kite_status(&KiteBrokerStatus::CancelPending, 100, 25);
        assert_eq!(pend.state, OrderState::PartiallyFilled);
        assert!(pend.in_flight.pending_cancel);
    }

    #[test]
    fn protective_stop_strictly_requires_reducing_position() {
        let exit_tag = ClientTag::generate(OrderRole::ExitOrStop);
        // OMX Sell on long position -> protective
        assert!(is_protective_stop(
            Some(&exit_tag),
            OrderType::Limit,
            Side::Sell,
            50
        ));
        // OMX Sell on FLAT or SHORT position -> adds risk, MUST NOT be kept by Halt!
        assert!(!is_protective_stop(
            Some(&exit_tag),
            OrderType::Limit,
            Side::Sell,
            0
        ));
        assert!(!is_protective_stop(
            Some(&exit_tag),
            OrderType::Limit,
            Side::Sell,
            -50
        ));
        // External untagged SL Sell on long -> protective
        assert!(is_protective_stop(
            None,
            OrderType::StopLossLimit,
            Side::Sell,
            50
        ));
        // Breakout SL Buy on long -> NOT protective
        assert!(!is_protective_stop(
            None,
            OrderType::StopLossLimit,
            Side::Buy,
            50
        ));
    }

    #[test]
    fn blocker_7_tier3_search_still_matches_after_30s_escalation() {
        let t0 = Utc::now();
        let mut local = Order::new_draft(
            "acc-1",
            TradingMode::Live,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderType::Limit,
            Validity::Day,
            10,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            None,
            None,
            t0,
        )
        .unwrap();

        local.apply(OrderEvent::BeginRiskCheck, t0).unwrap();
        local.apply(OrderEvent::RiskPassedAndDequeued, t0).unwrap();
        local
            .apply(OrderEvent::SubmissionAmbiguous, t0 + Duration::seconds(3))
            .unwrap();
        // Escalation at t + 30s moves updated_utc forward by 30s!
        local
            .apply(
                OrderEvent::EscalateUnknownTimeout,
                t0 + Duration::seconds(30),
            )
            .unwrap();

        let stripped = BrokerOrderSnapshot {
            broker_order_id: "B-STRIPPED".into(),
            parent_order_id: None,
            tag: None,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            quantity: 10,
            filled_quantity: 0,
            trigger_price: None,
            price: Some(Price::from_str_exact("1500.00").unwrap()),
            status: KiteBrokerStatus::Open,
            status_message: None,
            order_timestamp_utc: t0 + Duration::seconds(1),
        };
        assert_eq!(
            reconcile_unknown_order(&local, &[stripped], &[]),
            ReconcileMatch::Tier3HeuristicCandidates {
                candidate_order_ids: vec!["B-STRIPPED".into()]
            }
        );
    }
}
