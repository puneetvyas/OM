use crate::instrument::{Exchange, OrderType, Product, Side, Validity};
use crate::money::{Money, Price};
use crate::tag::{ClientTag, OrderRole};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Hardened 10-state order lifecycle (ADR-07..13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderState {
    Draft,
    RiskCheck,
    Submitting,
    /// Ambiguous in-flight state; `escalated` flips true at 30s unmatched (non-terminal, ADR-10).
    Unknown { escalated: bool },
    /// Live on exchange, 0 filled.
    Acknowledged,
    /// Live on exchange, `0 < filled_qty < qty` (ADR-07).
    PartiallyFilled,
    /// Terminal: 100% filled (`remaining_qty == 0`).
    Filled,
    /// Terminal: `filled_qty > 0`, unfilled remainder cancelled/expired (ADR-07).
    PartiallyCancelled,
    /// Terminal: blocked by Risk Gate, Halt, or policy; zero broker I/O.
    Blocked,
    /// Terminal: `filled_qty == 0` (discarded draft, reject, cancel, expiry, or resolved Unknown).
    NotFilled,
}

impl OrderState {
    /// Strict monotonic state rank used to reject out-of-order stale events (ADR-12).
    pub fn monotonic_rank(self) -> u8 {
        match self {
            Self::Draft => 1,
            Self::RiskCheck => 2,
            Self::Submitting | Self::Unknown { .. } => 3,
            Self::Acknowledged => 4,
            Self::PartiallyFilled => 5,
            Self::Filled | Self::PartiallyCancelled | Self::Blocked | Self::NotFilled => 9,
        }
    }

    pub fn is_terminal(self) -> bool {
        self.monotonic_rank() == 9
    }

    /// True if the order currently has resting quantity on the exchange (swept by Halt/Flatten).
    pub fn is_live_on_exchange(self) -> bool {
        matches!(self, Self::Acknowledged | Self::PartiallyFilled)
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Draft => "Draft",
            Self::RiskCheck => "RiskCheck",
            Self::Submitting => "Submitting",
            Self::Unknown { escalated: false } => "Unknown",
            Self::Unknown { escalated: true } => "UnknownEscalated",
            Self::Acknowledged => "Acknowledged",
            Self::PartiallyFilled => "PartiallyFilled",
            Self::Filled => "Filled",
            Self::PartiallyCancelled => "PartiallyCancelled",
            Self::Blocked => "Blocked",
            Self::NotFilled => "NotFilled",
        }
    }

    pub fn from_db_str(s: &str) -> Result<Self, String> {
        match s {
            "Draft" => Ok(Self::Draft),
            "RiskCheck" => Ok(Self::RiskCheck),
            "Submitting" => Ok(Self::Submitting),
            "Unknown" => Ok(Self::Unknown { escalated: false }),
            "UnknownEscalated" => Ok(Self::Unknown { escalated: true }),
            "Acknowledged" => Ok(Self::Acknowledged),
            "PartiallyFilled" => Ok(Self::PartiallyFilled),
            "Filled" => Ok(Self::Filled),
            "PartiallyCancelled" => Ok(Self::PartiallyCancelled),
            "Blocked" => Ok(Self::Blocked),
            "NotFilled" => Ok(Self::NotFilled),
            other => Err(format!("unknown OrderState: {other}")),
        }
    }
}

/// Explicit in-flight broker operation overlay on live states (ADR-11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PendingOp {
    #[default]
    None,
    PendingReplace {
        new_price: Option<Price>,
        new_qty: Option<u64>,
        /// Worst-case exposure `max(old_exposure, new_exposure)` reserved until replace ACK/reject.
        reserved_exposure: Money,
    },
    PendingCancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TradingMode {
    Paper,
    Live,
}

impl TradingMode {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Paper => "paper",
            Self::Live => "live",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderSource {
    Ui,
    Cli,
    Basket { basket_id: String },
    AlertRule { alert_id: String },
    Strategy {
        strategy_id: String,
        version: String,
        signal: String,
    },
    Schedule { schedule_id: String },
    /// Placed outside OM (e.g., Kite mobile/web — ACT-9).
    External,
    /// Hydrated from Kite on cold empty-DB rebuild (ADR-13).
    Rebuilt,
}

impl OrderSource {
    /// True if automated (blocked from Kite CLI adapter per ACT-12).
    pub fn is_automated(&self) -> bool {
        matches!(
            self,
            Self::Strategy { .. } | Self::Schedule { .. } | Self::AlertRule { .. }
        )
    }
}

/// Market-order protection policy: never allows zero (Regulatory Rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketProtection {
    Auto,
    Percent(#[serde(with = "rust_decimal::serde::str")] Decimal),
}

impl MarketProtection {
    pub fn percent(pct: Decimal) -> Result<Self, &'static str> {
        if pct <= Decimal::ZERO {
            return Err("market protection must never be zero or negative");
        }
        Ok(Self::Percent(pct))
    }
}

/// How an `Unknown` order may legitimately resolve to `NotFilled` (never via 30s timer alone!).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnknownResolutionSource {
    BrokerRejectedOrCancelled { raw_reason: String },
    OperatorConfirmedDead { operator_note: String },
    EodSettlementAbsent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub internal_id: Uuid,
    pub parent_internal_id: Option<Uuid>,
    pub request_id: Option<String>,
    pub client_tag: ClientTag,
    pub broker_order_id: Option<String>,
    pub account_id: String,
    pub mode: TradingMode,
    pub source: OrderSource,
    pub role: OrderRole,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub side: Side,
    pub product: Product,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub filled_quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub market_protection: Option<MarketProtection>,
    pub state: OrderState,
    pub pending_op: PendingOp,
    /// Persisted deferred cancel latch for Submitting/Unknown (ADR-08).
    pub cancel_requested: bool,
    pub mod_count: u8,
    pub broker_sub_status: Option<String>,
    pub reject_reason_plain: Option<String>,
    pub reject_reason_raw: Option<String>,
    pub created_utc: DateTime<Utc>,
    pub updated_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderEvent {
    BeginRiskCheck,
    DiscardDraft,
    RiskBlocked {
        reason: String,
    },
    RiskPassedAndDequeued,
    /// Broker HTTP 200 ACK or Tier-1 tag match open (`filled_qty == 0`).
    BrokerAcknowledged {
        broker_order_id: String,
        sub_status: Option<String>,
    },
    /// Synchronous broker 4xx rejection on Submitting.
    BrokerSyncRejected {
        plain_reason: String,
        raw_reason: String,
    },
    /// Timeout, drop, 5xx, or crash-boot promotion from Submitting.
    SubmissionAmbiguous,
    /// 30s elapsed unmatched in Unknown -> non-terminal Escalated + Symbol Held (ADR-10).
    EscalateUnknownTimeout,
    /// Operator / broker / EOD resolves Unknown to NotFilled (never timer alone).
    ResolveUnknownNotFilled {
        resolution: UnknownResolutionSource,
    },
    /// User or Halt requests cancel (latches if in Submitting/Unknown; sets PendingCancel if live).
    RequestCancel,
    /// User/strategy initiates modify on live order (`mod_count < 25`).
    RequestReplace {
        new_price: Option<Price>,
        new_qty: Option<u64>,
        reserved_exposure: Money,
        max_modifications: u8,
    },
    /// Broker confirmed modify.
    ReplaceAccepted {
        price: Option<Price>,
        qty: u64,
    },
    /// Exchange rejected modify -> order stays LIVE at old price/qty (ADR-11).
    ReplaceRejected {
        reason: String,
    },
    /// Deduplicated trade fill (also works directly from Submitting/Unknown via WS/sync, ADR-12).
    TradeFill {
        broker_order_id: String,
        cumulative_filled: u64,
    },
    /// Broker confirmed cancel/expiry/reject with `filled_qty == 0`.
    ClosedZeroFill {
        plain_reason: String,
        raw_reason: Option<String>,
    },
    /// Broker confirmed cancel/IOC/Day expiry with `0 < filled_qty < qty` (ADR-07 / ADR-12).
    ClosedPartialCancelled {
        broker_order_id: String,
        cumulative_filled: u64,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    Transitioned,
    /// Out-of-order lower-rank event safely ignored (ADR-12).
    IgnoredStale,
    /// Transitioned AND caller must immediately dispatch `DELETE /orders` for latched cancel (ADR-08).
    TransitionedFireLatchedCancel,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransitionError {
    #[error("forbidden transition from {from:?} on event {event}")]
    Forbidden { from: OrderState, event: &'static str },
    #[error("modification cap reached ({current}/{max})")]
    ModificationCapReached { current: u8, max: u8 },
    #[error("in-flight operation already active: {0}")]
    PendingOpActive(&'static str),
    #[error("invalid fill quantity: cumulative {cumulative} exceeds order qty {order_qty}")]
    InvalidFillQuantity { cumulative: u64, order_qty: u64 },
    #[error("cannot mark PartiallyFilled order as NotFilled (use ClosedPartialCancelled)")]
    CannotEraseExecutedFills,
    #[error("market order must specify non-zero market protection")]
    MissingMarketProtection,
}

impl Order {
    #[allow(clippy::too_many_arguments)]
    pub fn new_draft(
        account_id: impl Into<String>,
        mode: TradingMode,
        source: OrderSource,
        role: OrderRole,
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        instrument_token: u64,
        side: Side,
        product: Product,
        order_type: OrderType,
        validity: Validity,
        quantity: u64,
        price: Option<Price>,
        trigger_price: Option<Price>,
        market_protection: Option<MarketProtection>,
        request_id: Option<String>,
        parent_internal_id: Option<Uuid>,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, TransitionError> {
        if matches!(order_type, OrderType::Market | OrderType::StopLossMarket)
            && market_protection.is_none()
        {
            return Err(TransitionError::MissingMarketProtection);
        }
        Ok(Self {
            internal_id: Uuid::now_v7(),
            parent_internal_id,
            request_id,
            client_tag: ClientTag::generate(role),
            broker_order_id: None,
            account_id: account_id.into(),
            mode,
            source,
            role,
            exchange,
            tradingsymbol: tradingsymbol.into(),
            instrument_token,
            side,
            product,
            order_type,
            validity,
            quantity,
            filled_quantity: 0,
            price,
            trigger_price,
            market_protection,
            state: OrderState::Draft,
            pending_op: PendingOp::None,
            cancel_requested: false,
            mod_count: 0,
            broker_sub_status: None,
            reject_reason_plain: None,
            reject_reason_raw: None,
            created_utc: now_utc,
            updated_utc: now_utc,
        })
    }

    pub fn remaining_quantity(&self) -> u64 {
        if self.state.is_terminal() {
            0
        } else {
            self.quantity.saturating_sub(self.filled_quantity)
        }
    }

    /// Applies an event through the hardened 10-state FSM, enforcing all ADR-07..13 invariants.
    pub fn apply(
        &mut self,
        event: OrderEvent,
        now_utc: DateTime<Utc>,
    ) -> Result<TransitionOutcome, TransitionError> {
        match (self.state, event) {
            // Draft -> RiskCheck
            (OrderState::Draft, OrderEvent::BeginRiskCheck) => {
                self.state = OrderState::RiskCheck;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            // Draft -> NotFilled (discarded/preview)
            (OrderState::Draft, OrderEvent::DiscardDraft) => {
                self.state = OrderState::NotFilled;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // RiskCheck -> Blocked
            (OrderState::RiskCheck, OrderEvent::RiskBlocked { reason }) => {
                self.state = OrderState::Blocked;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            // RiskCheck -> Submitting
            (OrderState::RiskCheck, OrderEvent::RiskPassedAndDequeued) => {
                self.state = OrderState::Submitting;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // In-flight Cancel Latch before broker_order_id exists (ADR-08)
            (OrderState::Submitting | OrderState::Unknown { .. }, OrderEvent::RequestCancel) => {
                self.cancel_requested = true;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Submitting / Unknown -> Acknowledged
            (
                OrderState::Submitting | OrderState::Unknown { .. },
                OrderEvent::BrokerAcknowledged {
                    broker_order_id,
                    sub_status,
                },
            ) => {
                self.broker_order_id = Some(broker_order_id);
                self.broker_sub_status = sub_status;
                self.state = OrderState::Acknowledged;
                self.updated_utc = now_utc;
                if self.cancel_requested {
                    self.pending_op = PendingOp::PendingCancel;
                    Ok(TransitionOutcome::TransitionedFireLatchedCancel)
                } else {
                    Ok(TransitionOutcome::Transitioned)
                }
            }

            // Monotonic guard: late HTTP 200 ACK arriving after WS already advanced state (ADR-12)
            (
                state,
                OrderEvent::BrokerAcknowledged {
                    broker_order_id, ..
                },
            ) if state.monotonic_rank() >= OrderState::Acknowledged.monotonic_rank() => {
                if self.broker_order_id.is_none() {
                    self.broker_order_id = Some(broker_order_id);
                }
                Ok(TransitionOutcome::IgnoredStale)
            }

            // Submitting -> NotFilled (sync 4xx reject)
            (
                OrderState::Submitting,
                OrderEvent::BrokerSyncRejected {
                    plain_reason,
                    raw_reason,
                },
            ) => {
                self.state = OrderState::NotFilled;
                self.reject_reason_plain = Some(plain_reason);
                self.reject_reason_raw = Some(raw_reason);
                self.cancel_requested = false;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Submitting -> Unknown (timeout / 5xx / crash boot)
            (OrderState::Submitting, OrderEvent::SubmissionAmbiguous) => {
                self.state = OrderState::Unknown { escalated: false };
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Unknown -> Unknown { escalated: true } at 30s (NEVER auto-NotFilled! ADR-10)
            (OrderState::Unknown { .. }, OrderEvent::EscalateUnknownTimeout) => {
                self.state = OrderState::Unknown { escalated: true };
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Unknown -> NotFilled (ONLY via explicit broker match / operator / EOD, ADR-10)
            (OrderState::Unknown { .. }, OrderEvent::ResolveUnknownNotFilled { resolution }) => {
                let reason = match resolution {
                    UnknownResolutionSource::BrokerRejectedOrCancelled { raw_reason } => raw_reason,
                    UnknownResolutionSource::OperatorConfirmedDead { operator_note } => {
                        format!("Operator resolved dead: {operator_note}")
                    }
                    UnknownResolutionSource::EodSettlementAbsent => {
                        "EOD settlement confirmed absent".to_string()
                    }
                };
                self.state = OrderState::NotFilled;
                self.reject_reason_plain = Some(reason);
                self.cancel_requested = false;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Live order Cancel -> PendingCancel overlay (ADR-11)
            (OrderState::Acknowledged | OrderState::PartiallyFilled, OrderEvent::RequestCancel) => {
                if matches!(self.pending_op, PendingOp::PendingCancel) {
                    return Err(TransitionError::PendingOpActive("PendingCancel"));
                }
                self.pending_op = PendingOp::PendingCancel;
                self.cancel_requested = true;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Live order Modify -> PendingReplace overlay (ADR-11)
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::RequestReplace {
                    new_price,
                    new_qty,
                    reserved_exposure,
                    max_modifications,
                },
            ) => {
                if !matches!(self.pending_op, PendingOp::None) {
                    return Err(TransitionError::PendingOpActive("in-flight op"));
                }
                if self.mod_count >= max_modifications {
                    return Err(TransitionError::ModificationCapReached {
                        current: self.mod_count,
                        max: max_modifications,
                    });
                }
                self.pending_op = PendingOp::PendingReplace {
                    new_price,
                    new_qty,
                    reserved_exposure,
                };
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Replace accepted on live order
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::ReplaceAccepted { price, qty },
            ) => {
                self.price = price;
                self.quantity = qty;
                self.mod_count = self.mod_count.saturating_add(1);
                self.pending_op = PendingOp::None;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Replace rejected -> order stays LIVE at old price/qty (ADR-11!)
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::ReplaceRejected { reason },
            ) => {
                self.pending_op = PendingOp::None;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // Trade fill (supports direct jump from Submitting/Unknown via WS/sync, ADR-12)
            (
                OrderState::Submitting
                | OrderState::Unknown { .. }
                | OrderState::Acknowledged
                | OrderState::PartiallyFilled,
                OrderEvent::TradeFill {
                    broker_order_id,
                    cumulative_filled,
                },
            ) => {
                if cumulative_filled == 0 || cumulative_filled > self.quantity {
                    return Err(TransitionError::InvalidFillQuantity {
                        cumulative: cumulative_filled,
                        order_qty: self.quantity,
                    });
                }
                if cumulative_filled <= self.filled_quantity {
                    return Ok(TransitionOutcome::IgnoredStale);
                }
                self.broker_order_id = Some(broker_order_id);
                self.filled_quantity = cumulative_filled;
                self.updated_utc = now_utc;
                if cumulative_filled == self.quantity {
                    self.state = OrderState::Filled;
                    self.pending_op = PendingOp::None;
                    self.cancel_requested = false;
                    Ok(TransitionOutcome::Transitioned)
                } else {
                    self.state = OrderState::PartiallyFilled;
                    if self.cancel_requested && !matches!(self.pending_op, PendingOp::PendingCancel) {
                        self.pending_op = PendingOp::PendingCancel;
                        Ok(TransitionOutcome::TransitionedFireLatchedCancel)
                    } else {
                        Ok(TransitionOutcome::Transitioned)
                    }
                }
            }

            // Closed with 0 fills (ONLY from Acknowledged; forbidden from PartiallyFilled!)
            (
                OrderState::Acknowledged,
                OrderEvent::ClosedZeroFill {
                    plain_reason,
                    raw_reason,
                },
            ) => {
                self.state = OrderState::NotFilled;
                self.pending_op = PendingOp::None;
                self.cancel_requested = false;
                self.reject_reason_plain = Some(plain_reason);
                self.reject_reason_raw = raw_reason;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            (OrderState::PartiallyFilled, OrderEvent::ClosedZeroFill { .. }) => {
                Err(TransitionError::CannotEraseExecutedFills)
            }

            // Closed partially filled + remainder cancelled/expired (supports IOC direct from Submitting/Ack, ADR-12)
            (
                OrderState::Submitting
                | OrderState::Unknown { .. }
                | OrderState::Acknowledged
                | OrderState::PartiallyFilled,
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id,
                    cumulative_filled,
                    reason,
                },
            ) => {
                if cumulative_filled == 0 || cumulative_filled >= self.quantity {
                    return Err(TransitionError::InvalidFillQuantity {
                        cumulative: cumulative_filled,
                        order_qty: self.quantity,
                    });
                }
                self.broker_order_id = Some(broker_order_id);
                self.filled_quantity = self.filled_quantity.max(cumulative_filled);
                self.state = OrderState::PartiallyCancelled;
                self.pending_op = PendingOp::None;
                self.cancel_requested = false;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // All other transitions are strictly forbidden.
            (from, ev) => Err(TransitionError::Forbidden {
                from,
                event: ev.name(),
            }),
        }
    }
}

impl OrderEvent {
    fn name(&self) -> &'static str {
        match self {
            Self::BeginRiskCheck => "BeginRiskCheck",
            Self::DiscardDraft => "DiscardDraft",
            Self::RiskBlocked { .. } => "RiskBlocked",
            Self::RiskPassedAndDequeued => "RiskPassedAndDequeued",
            Self::BrokerAcknowledged { .. } => "BrokerAcknowledged",
            Self::BrokerSyncRejected { .. } => "BrokerSyncRejected",
            Self::SubmissionAmbiguous => "SubmissionAmbiguous",
            Self::EscalateUnknownTimeout => "EscalateUnknownTimeout",
            Self::ResolveUnknownNotFilled { .. } => "ResolveUnknownNotFilled",
            Self::RequestCancel => "RequestCancel",
            Self::RequestReplace { .. } => "RequestReplace",
            Self::ReplaceAccepted { .. } => "ReplaceAccepted",
            Self::ReplaceRejected { .. } => "ReplaceRejected",
            Self::TradeFill { .. } => "TradeFill",
            Self::ClosedZeroFill { .. } => "ClosedZeroFill",
            Self::ClosedPartialCancelled { .. } => "ClosedPartialCancelled",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn market_order_requires_non_zero_protection() {
        let err = Order::new_draft(
            "acc-1",
            TradingMode::Paper,
            OrderSource::Ui,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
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
            Utc::now(),
        )
        .unwrap_err();
        assert_eq!(err, TransitionError::MissingMarketProtection);
        assert!(MarketProtection::percent(Decimal::ZERO).is_err());
    }

    #[test]
    fn forbids_bypassing_risk_check_and_resending_unknown() {
        let now = Utc::now();
        let mut o = sample_limit_order();
        // Draft -> Submitting forbidden
        assert!(matches!(
            o.apply(OrderEvent::RiskPassedAndDequeued, now),
            Err(TransitionError::Forbidden { .. })
        ));
        o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        o.apply(OrderEvent::SubmissionAmbiguous, now).unwrap();
        // Unknown -> Submitting forbidden (never auto-resend)
        assert!(matches!(
            o.apply(OrderEvent::RiskPassedAndDequeued, now),
            Err(TransitionError::Forbidden { .. })
        ));
    }

    #[test]
    fn inflight_cancel_latch_fires_on_ack_and_partial_cancel_preserves_fills() {
        let now = Utc::now();
        let mut o = sample_limit_order();
        o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        // Cancel requested BEFORE broker ACK arrives (ADR-08)
        o.apply(OrderEvent::RequestCancel, now).unwrap();
        assert!(o.cancel_requested);

        // ACK lands -> must instruct caller to fire DELETE immediately
        let outcome = o
            .apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "261227001".into(),
                    sub_status: Some("OPEN".into()),
                },
                now,
            )
            .unwrap();
        assert_eq!(outcome, TransitionOutcome::TransitionedFireLatchedCancel);
        assert_eq!(o.pending_op, PendingOp::PendingCancel);

        // Partial fill beats cancel -> PartiallyFilled
        o.apply(
            OrderEvent::TradeFill {
                broker_order_id: "261227001".into(),
                cumulative_filled: 40,
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::PartiallyFilled);
        assert_eq!(o.remaining_quantity(), 60);

        // Cannot transition PartiallyFilled -> NotFilled
        assert_eq!(
            o.apply(
                OrderEvent::ClosedZeroFill {
                    plain_reason: "cancelled".into(),
                    raw_reason: None
                },
                now
            ),
            Err(TransitionError::CannotEraseExecutedFills)
        );

        // Remainder cancelled -> PartiallyCancelled (fills preserved!)
        o.apply(
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: "261227001".into(),
                cumulative_filled: 40,
                reason: "User cancelled remainder".into(),
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::PartiallyCancelled);
        assert_eq!(o.filled_quantity, 40);
        assert_eq!(o.remaining_quantity(), 0);
    }

    #[test]
    fn ws_complete_before_http_ack_and_monotonic_rank_rejects_regression() {
        let now = Utc::now();
        let mut o = sample_limit_order();
        o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();

        // WS fill beats HTTP 200 ACK (ADR-12)
        o.apply(
            OrderEvent::TradeFill {
                broker_order_id: "261227999".into(),
                cumulative_filled: 100,
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::Filled);

        // Late HTTP 200 ACK must NOT regress Filled -> Acknowledged
        let outcome = o
            .apply(
                OrderEvent::BrokerAcknowledged {
                    broker_order_id: "261227999".into(),
                    sub_status: Some("OPEN".into()),
                },
                now,
            )
            .unwrap();
        assert_eq!(outcome, TransitionOutcome::IgnoredStale);
        assert_eq!(o.state, OrderState::Filled);
    }

    #[test]
    fn unknown_30s_escalation_stays_non_terminal_and_modify_reject_keeps_order_live() {
        let now = Utc::now();
        let mut o = sample_limit_order();
        o.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        o.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        o.apply(OrderEvent::SubmissionAmbiguous, now).unwrap();
        o.apply(OrderEvent::EscalateUnknownTimeout, now).unwrap();
        assert_eq!(o.state, OrderState::Unknown { escalated: true });
        assert!(!o.state.is_terminal());

        // Late match at 45s still succeeds cleanly
        o.apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: "261227555".into(),
                sub_status: Some("OPEN".into()),
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::Acknowledged);

        // Modify rejected by exchange leaves order live at old price/qty (ADR-11)
        o.apply(
            OrderEvent::RequestReplace {
                new_price: Some(Price::from_str_exact("1510.00").unwrap()),
                new_qty: Some(120),
                reserved_exposure: Money::from_str_exact("181200.00").unwrap(),
                max_modifications: 25,
            },
            now,
        )
        .unwrap();
        o.apply(
            OrderEvent::ReplaceRejected {
                reason: "RMS insufficient margin".into(),
            },
            now,
        )
        .unwrap();
        assert_eq!(o.state, OrderState::Acknowledged);
        assert_eq!(o.pending_op, PendingOp::None);
        assert_eq!(o.quantity, 100);
        assert_eq!(o.price, Some(Price::from_str_exact("1500.00").unwrap()));
    }
}
