use crate::instrument::{Exchange, OrderType, Product, Side};
use crate::money::Price;
use crate::order::{Order, OrderState, PendingOp};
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
    pub pending_op: PendingOp,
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
            pending_op: PendingOp::None,
        },
        KiteBrokerStatus::ModifyPending => MappedBrokerState {
            state: base_live,
            pending_op: PendingOp::PendingReplace {
                new_price: None,
                new_qty: None,
                reserved_exposure: crate::money::Money::ZERO,
            },
        },
        KiteBrokerStatus::CancelPending => MappedBrokerState {
            state: base_live,
            pending_op: PendingOp::PendingCancel,
        },
        KiteBrokerStatus::Complete => MappedBrokerState {
            state: OrderState::Filled,
            pending_op: PendingOp::None,
        },
        KiteBrokerStatus::Cancelled => {
            if filled_quantity > 0 {
                MappedBrokerState {
                    state: OrderState::PartiallyCancelled,
                    pending_op: PendingOp::None,
                }
            } else {
                MappedBrokerState {
                    state: OrderState::NotFilled,
                    pending_op: PendingOp::None,
                }
            }
        }
        KiteBrokerStatus::Rejected => MappedBrokerState {
            state: OrderState::NotFilled,
            pending_op: PendingOp::None,
        },
    }
}

/// Determines whether a resting order is a protective stop-loss that Halt must preserve (STP-1, ADR-13).
///
/// Uses BOTH OM's `OMX` tag role AND a position-reducing check so cold rebuilds never cancel stops.
pub fn is_protective_stop(
    tag: Option<&ClientTag>,
    order_type: OrderType,
    side: Side,
    net_position_qty: i64,
) -> bool {
    let tagged_exit = tag.and_then(|t| t.role()) == Some(OrderRole::ExitOrStop);
    let is_sl_type = matches!(
        order_type,
        OrderType::StopLossLimit | OrderType::StopLossMarket
    );
    let reduces_position = match side {
        Side::Sell => net_position_qty > 0,
        Side::Buy => net_position_qty < 0,
    };
    tagged_exit || (is_sl_type && reduces_position)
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
    pub status: KiteBrokerStatus,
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

    // Tier 3: Heuristic candidate scan (NEVER auto-bind — operator confirmation required).
    let window_start = local.updated_utc - Duration::seconds(5);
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
    use crate::order::{OrderSource, TradingMode};

    #[test]
    fn maps_kite_cancelled_with_partial_fills_to_partially_cancelled() {
        let m = map_kite_status(&KiteBrokerStatus::Cancelled, 100, 40);
        assert_eq!(m.state, OrderState::PartiallyCancelled);

        let m0 = map_kite_status(&KiteBrokerStatus::Cancelled, 100, 0);
        assert_eq!(m0.state, OrderState::NotFilled);

        let m_pend = map_kite_status(&KiteBrokerStatus::CancelPending, 100, 25);
        assert_eq!(m_pend.state, OrderState::PartiallyFilled);
        assert_eq!(m_pend.pending_op, PendingOp::PendingCancel);
    }

    #[test]
    fn protective_stop_detected_by_tag_or_reducing_sl() {
        let exit_tag = ClientTag::generate(OrderRole::ExitOrStop);
        assert!(is_protective_stop(
            Some(&exit_tag),
            OrderType::Limit,
            Side::Sell,
            0
        ));
        // Even without OM tag (external Kite stop), SL opposite to net long is protected!
        assert!(is_protective_stop(
            None,
            OrderType::StopLossLimit,
            Side::Sell,
            50
        ));
        // Breakout entry SL on same side as flat/long is NOT a protective stop.
        assert!(!is_protective_stop(
            None,
            OrderType::StopLossLimit,
            Side::Buy,
            50
        ));
    }

    #[test]
    fn three_tier_reconciliation_never_auto_binds_tier3() {
        let now = Utc::now();
        let local = Order::new_draft(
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
            now,
        )
        .unwrap();

        let exact = BrokerOrderSnapshot {
            broker_order_id: "B-1".into(),
            parent_order_id: None,
            tag: Some(local.client_tag.as_str().into()),
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            quantity: 10,
            filled_quantity: 0,
            price: Some(Price::from_str_exact("1500.00").unwrap()),
            status: KiteBrokerStatus::Open,
            order_timestamp_utc: now,
        };
        assert_eq!(
            reconcile_unknown_order(&local, &[exact], &[]),
            ReconcileMatch::Tier1Exact {
                broker_order_id: "B-1".into()
            }
        );

        let stripped = BrokerOrderSnapshot {
            broker_order_id: "B-2".into(),
            parent_order_id: None,
            tag: None,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Limit,
            quantity: 10,
            filled_quantity: 0,
            price: Some(Price::from_str_exact("1500.00").unwrap()),
            status: KiteBrokerStatus::Open,
            order_timestamp_utc: now,
        };
        assert_eq!(
            reconcile_unknown_order(&local, &[stripped], &[]),
            ReconcileMatch::Tier3HeuristicCandidates {
                candidate_order_ids: vec!["B-2".into()]
            }
        );
    }
}
