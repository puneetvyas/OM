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
    Unknown {
        escalated: bool,
    },
    /// Live on exchange, 0 filled.
    Acknowledged,
    /// Live on exchange, `0 < filled_qty < qty` (or filled == old_qty while qty-increase replace is in flight).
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

/// In-flight modify request metadata tracked independently from `pending_cancel` (ADR-11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReplace {
    pub new_price: Option<Price>,
    pub new_trigger_price: Option<Price>,
    pub new_qty: Option<u64>,
    /// Worst-case exposure `max(old_exposure, new_exposure)` reserved until replace ACK/reject.
    pub reserved_exposure: Money,
    /// Remaining requested terms, persisted so a modify whose broker reply was lost can still be
    /// reconciled after a restart. Applied to the order only by `ReplaceAccepted`.
    #[serde(default)]
    pub new_terms: Option<ReplaceTerms>,
}

/// Order type, validity and protection requested by an in-flight modify.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceTerms {
    pub order_type: OrderType,
    pub validity: Validity,
    pub market_protection: Option<MarketProtection>,
}

/// Orthogonal in-flight broker operation flags on live states (ADR-11).
///
/// Keeping `pending_replace` and `pending_cancel` orthogonal guarantees that a modify reply
/// (`ReplaceAccepted` / `ReplaceRejected`) NEVER erases an in-flight cancel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InFlightOps {
    pub pending_replace: Option<PendingReplace>,
    pub pending_cancel: bool,
}

impl InFlightOps {
    pub fn clear_all(&mut self) {
        self.pending_replace = None;
        self.pending_cancel = false;
    }

    pub fn is_idle(&self) -> bool {
        self.pending_replace.is_none() && !self.pending_cancel
    }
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
    Basket {
        basket_id: String,
    },
    AlertRule {
        alert_id: String,
    },
    Strategy {
        strategy_id: String,
        version: String,
        signal: String,
    },
    Schedule {
        schedule_id: String,
    },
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
    pub in_flight: InFlightOps,
    /// Persisted deferred cancel latch for Submitting/Unknown (ADR-08).
    pub cancel_requested: bool,
    pub mod_count: u8,
    pub broker_sub_status: Option<String>,
    pub reject_reason_plain: Option<String>,
    pub reject_reason_raw: Option<String>,
    /// Optimistic concurrency version checked by SQLite ledger on every update.
    pub version: u64,
    /// Immutable timestamp recorded once when entering `Submitting` (used for Tier-3 window, ADR-10).
    pub submitted_utc: Option<DateTime<Utc>>,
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
    /// User or Halt requests cancel (latches if in Submitting/Unknown; sets pending_cancel if live).
    RequestCancel,
    /// Broker/exchange rejected an in-flight cancel; clears `pending_cancel` so retries/Flatten work.
    CancelRejected {
        reason: String,
    },
    /// User/strategy initiates modify on live order (`mod_count < 25`).
    RequestReplace {
        new_price: Option<Price>,
        new_trigger_price: Option<Price>,
        new_qty: Option<u64>,
        /// `None` keeps the order type, validity and protection, and an absent price then keeps the
        /// current one. `Some` makes the request complete: an absent price means no price.
        new_terms: Option<ReplaceTerms>,
        reserved_exposure: Money,
        max_modifications: u8,
    },
    /// Broker confirmed modify.
    ReplaceAccepted {
        price: Option<Price>,
        trigger_price: Option<Price>,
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
    /// Broker confirmed cancel/expiry/reject with `filled_qty == 0` (also valid from Submitting/Unknown).
    ClosedZeroFill {
        broker_order_id: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionOutcome {
    Transitioned,
    /// Harmless out-of-order / duplicate event safely ignored (INT-5, ADR-12).
    IgnoredStale,
    /// Transitioned AND caller must immediately dispatch `DELETE /orders` for latched cancel (ADR-08).
    TransitionedFireLatchedCancel,
    /// Live broker activity arrived on a dead/mismatched terminal order -> caller MUST trigger auto-Halt (STP-4).
    AnomalyRequireHalt {
        reason: String,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransitionError {
    #[error("invalid draft order: {0}")]
    InvalidDraft(&'static str),
    #[error("forbidden transition from {from:?} on event {event}")]
    Forbidden {
        from: OrderState,
        event: &'static str,
    },
    #[error("modification cap reached ({current}/{max})")]
    ModificationCapReached { current: u8, max: u8 },
    #[error("in-flight operation already active: {0}")]
    PendingOpActive(&'static str),
    #[error("no matching in-flight operation active: {0}")]
    NoPendingOp(&'static str),
    #[error("invalid replace parameters: {0}")]
    InvalidReplaceParameters(&'static str),
    #[error("invalid fill quantity: cumulative {cumulative} exceeds max qty {order_qty}")]
    InvalidFillQuantity { cumulative: u64, order_qty: u64 },
    #[error("cannot mark filled order as NotFilled (executed fills cannot be erased)")]
    CannotEraseExecutedFills,
    #[error("market order must specify non-zero market protection")]
    MissingMarketProtection,
}

fn validate_order_prices(
    order_type: OrderType,
    price: Option<Price>,
    trigger_price: Option<Price>,
) -> Result<(), &'static str> {
    let positive = |p: Price| p.as_decimal() > Decimal::ZERO;
    match order_type {
        OrderType::Market => Ok(()),
        OrderType::Limit => match price {
            Some(p) if positive(p) => Ok(()),
            _ => Err("Limit order requires a positive limit price"),
        },
        OrderType::StopLossLimit => match (price, trigger_price) {
            (Some(p), Some(t)) if positive(p) && positive(t) => Ok(()),
            _ => Err("StopLossLimit order requires positive price and trigger_price"),
        },
        OrderType::StopLossMarket => match trigger_price {
            Some(t) if positive(t) => Ok(()),
            _ => Err("StopLossMarket order requires a positive trigger_price"),
        },
    }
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
        if quantity == 0 {
            return Err(TransitionError::InvalidDraft("quantity must be > 0"));
        }
        if matches!(order_type, OrderType::Market | OrderType::StopLossMarket)
            && market_protection.is_none()
        {
            return Err(TransitionError::MissingMarketProtection);
        }
        validate_order_prices(order_type, price, trigger_price)
            .map_err(TransitionError::InvalidDraft)?;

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
            in_flight: InFlightOps::default(),
            cancel_requested: false,
            mod_count: 0,
            broker_sub_status: None,
            reject_reason_plain: None,
            reject_reason_raw: None,
            version: 1,
            submitted_utc: None,
            created_utc: now_utc,
            updated_utc: now_utc,
        })
    }

    /// Confirmed remaining quantity against the currently acknowledged `quantity`.
    /// For worst-case risk exposure when a qty-increase replace is in flight, use `max_remaining_quantity()`.
    pub fn remaining_quantity(&self) -> u64 {
        if self.state.is_terminal() {
            0
        } else {
            self.quantity.saturating_sub(self.filled_quantity)
        }
    }

    /// Worst-case remaining executable quantity for risk checks (ADR-11).
    /// Accounts for any in-flight quantity-increase replacement (`max(qty, pending_new_qty) - filled_qty`).
    pub fn max_remaining_quantity(&self) -> u64 {
        if self.state.is_terminal() {
            0
        } else {
            self.effective_max_quantity()
                .saturating_sub(self.filled_quantity)
        }
    }

    /// Maximum quantity currently exposed (accounts for an in-flight qty-increase replace).
    pub fn effective_max_quantity(&self) -> u64 {
        let pending_qty = self
            .in_flight
            .pending_replace
            .as_ref()
            .and_then(|r| r.new_qty)
            .unwrap_or(self.quantity);
        self.quantity.max(pending_qty)
    }

    /// Applies an event through the hardened 10-state FSM, enforcing all ADR-07..13 invariants.
    pub fn apply(
        &mut self,
        event: OrderEvent,
        now_utc: DateTime<Utc>,
    ) -> Result<TransitionOutcome, TransitionError> {
        match (self.state, event) {
            // --- Draft ---
            (OrderState::Draft, OrderEvent::BeginRiskCheck) => {
                self.state = OrderState::RiskCheck;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            (OrderState::Draft, OrderEvent::DiscardDraft) => {
                self.state = OrderState::NotFilled;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- RiskCheck ---
            (OrderState::RiskCheck, OrderEvent::RiskBlocked { reason }) => {
                self.state = OrderState::Blocked;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            (OrderState::RiskCheck, OrderEvent::RiskPassedAndDequeued) => {
                self.state = OrderState::Submitting;
                self.submitted_utc = Some(now_utc);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- In-flight Cancel Latch before broker_order_id exists (ADR-08) ---
            (OrderState::Submitting | OrderState::Unknown { .. }, OrderEvent::RequestCancel) => {
                self.cancel_requested = true;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Submitting / Unknown -> Acknowledged ---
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
                    self.in_flight.pending_cancel = true;
                    Ok(TransitionOutcome::TransitionedFireLatchedCancel)
                } else {
                    Ok(TransitionOutcome::Transitioned)
                }
            }

            // --- Late BrokerAcknowledged on Blocked -> ALWAYS ANOMALY (nothing ever left machine) ---
            (
                OrderState::Blocked,
                OrderEvent::BrokerAcknowledged {
                    broker_order_id, ..
                },
            ) => Ok(TransitionOutcome::AnomalyRequireHalt {
                reason: format!(
                    "broker ACK ({broker_order_id}) arrived for Blocked order (zero broker I/O expected)"
                ),
            }),

            // --- Late BrokerAcknowledged on NotFilled ---
            // Same bound broker_order_id = normal race (WS reject/IOC closed before HTTP 200 ACK) -> IgnoredStale.
            // Unbound (None, e.g., operator resolved Unknown dead) or different ID -> AnomalyRequireHalt!
            (
                OrderState::NotFilled,
                OrderEvent::BrokerAcknowledged {
                    broker_order_id, ..
                },
            ) => match &self.broker_order_id {
                Some(existing) if existing == &broker_order_id => {
                    Ok(TransitionOutcome::IgnoredStale)
                }
                other => Ok(TransitionOutcome::AnomalyRequireHalt {
                    reason: format!(
                        "broker ACK ({broker_order_id}) arrived for NotFilled order (bound={other:?})"
                    ),
                }),
            },

            // --- Late BrokerAcknowledged on live/filled/partial-cancelled orders (ADR-12) ---
            (
                OrderState::Acknowledged
                | OrderState::PartiallyFilled
                | OrderState::Filled
                | OrderState::PartiallyCancelled,
                OrderEvent::BrokerAcknowledged {
                    broker_order_id, ..
                },
            ) => match &self.broker_order_id {
                Some(existing) if existing != &broker_order_id => {
                    Ok(TransitionOutcome::AnomalyRequireHalt {
                        reason: format!(
                            "conflicting broker_order_id {broker_order_id} (expected {existing})"
                        ),
                    })
                }
                _ => {
                    if self.broker_order_id.is_none() {
                        self.broker_order_id = Some(broker_order_id);
                    }
                    Ok(TransitionOutcome::IgnoredStale)
                }
            },

            // --- Submitting -> NotFilled (sync 4xx reject) ---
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
                self.in_flight.clear_all();
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Submitting -> Unknown (timeout / 5xx / crash boot) ---
            (OrderState::Submitting, OrderEvent::SubmissionAmbiguous) => {
                self.state = OrderState::Unknown { escalated: false };
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Late HTTP timeout after WS already advanced state past Submitting ---
            (
                OrderState::Unknown { .. }
                | OrderState::Acknowledged
                | OrderState::PartiallyFilled
                | OrderState::Filled
                | OrderState::PartiallyCancelled
                | OrderState::NotFilled,
                OrderEvent::SubmissionAmbiguous,
            ) => Ok(TransitionOutcome::IgnoredStale),

            // --- Unknown -> Unknown { escalated: true } at 30s (NEVER auto-NotFilled! ADR-10) ---
            (OrderState::Unknown { .. }, OrderEvent::EscalateUnknownTimeout) => {
                self.state = OrderState::Unknown { escalated: true };
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Unknown -> NotFilled (ONLY via explicit broker match / operator / EOD) ---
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
                self.in_flight.clear_all();
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Live order Cancel -> pending_cancel overlay (orthogonal to pending_replace!) ---
            (OrderState::Acknowledged | OrderState::PartiallyFilled, OrderEvent::RequestCancel) => {
                if self.in_flight.pending_cancel {
                    return Err(TransitionError::PendingOpActive("PendingCancel"));
                }
                self.in_flight.pending_cancel = true;
                self.cancel_requested = true;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- CancelRejected on live order clears ONLY pending_cancel ---
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::CancelRejected { reason },
            ) => {
                if !self.in_flight.pending_cancel {
                    return Err(TransitionError::NoPendingOp("PendingCancel"));
                }
                self.in_flight.pending_cancel = false;
                self.cancel_requested = false;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- Live order Modify -> pending_replace overlay (blocked if ANY in-flight op active) ---
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::RequestReplace {
                    new_price,
                    new_trigger_price,
                    new_qty,
                    new_terms,
                    reserved_exposure,
                    max_modifications,
                },
            ) => {
                if self.in_flight.pending_cancel {
                    return Err(TransitionError::PendingOpActive("PendingCancel"));
                }
                if self.in_flight.pending_replace.is_some() {
                    return Err(TransitionError::PendingOpActive("PendingReplace"));
                }
                if self.mod_count >= max_modifications {
                    return Err(TransitionError::ModificationCapReached {
                        current: self.mod_count,
                        max: max_modifications,
                    });
                }
                if let Some(q) = new_qty {
                    if q == 0 || q < self.filled_quantity {
                        return Err(TransitionError::InvalidReplaceParameters(
                            "new_qty must be > 0 and >= filled_quantity",
                        ));
                    }
                }
                // Judge the order as it will be, so a change of order type is checked against the
                // new type's price requirements.
                let (order_type, price, trigger_price) = match new_terms {
                    Some(terms) => (terms.order_type, new_price, new_trigger_price),
                    None => (
                        self.order_type,
                        new_price.or(self.price),
                        new_trigger_price.or(self.trigger_price),
                    ),
                };
                validate_order_prices(order_type, price, trigger_price)
                    .map_err(TransitionError::InvalidReplaceParameters)?;

                self.in_flight.pending_replace = Some(PendingReplace {
                    new_price,
                    new_trigger_price,
                    new_qty,
                    reserved_exposure,
                    new_terms,
                });
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- ReplaceAccepted: validate params, clear ONLY pending_replace (keep pending_cancel!) ---
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::ReplaceAccepted {
                    price,
                    trigger_price,
                    qty,
                },
            ) => {
                let Some(pending) = &self.in_flight.pending_replace else {
                    return Err(TransitionError::NoPendingOp("PendingReplace"));
                };
                if qty == 0 || qty < self.filled_quantity {
                    return Err(TransitionError::InvalidReplaceParameters(
                        "accepted qty must be > 0 and >= filled_quantity",
                    ));
                }
                let new_terms = pending.new_terms;
                let accepted_type = new_terms.map_or(self.order_type, |t| t.order_type);
                validate_order_prices(accepted_type, price, trigger_price)
                    .map_err(TransitionError::InvalidReplaceParameters)?;

                if let Some(terms) = new_terms {
                    self.order_type = terms.order_type;
                    self.validity = terms.validity;
                    self.market_protection = terms.market_protection;
                }
                self.price = price;
                self.trigger_price = trigger_price;
                self.quantity = qty;
                self.mod_count = self.mod_count.saturating_add(1);
                self.in_flight.pending_replace = None;
                self.updated_utc = now_utc;

                // If fills already reached the accepted qty (e.g. modified down to filled_qty), close as Filled.
                if self.filled_quantity == self.quantity {
                    self.state = OrderState::Filled;
                    self.in_flight.clear_all();
                    self.cancel_requested = false;
                }
                Ok(TransitionOutcome::Transitioned)
            }

            // --- ReplaceRejected: clear ONLY pending_replace (keep pending_cancel!); promote if filled == old_qty ---
            (
                OrderState::Acknowledged | OrderState::PartiallyFilled,
                OrderEvent::ReplaceRejected { reason },
            ) => {
                if self.in_flight.pending_replace.is_none() {
                    return Err(TransitionError::NoPendingOp("PendingReplace"));
                }
                self.in_flight.pending_replace = None;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;

                // If 100/100 filled while 100->120 replace was in flight and replace failed, NOW close as Filled!
                if self.filled_quantity == self.quantity && self.filled_quantity > 0 {
                    self.state = OrderState::Filled;
                    self.in_flight.clear_all();
                    self.cancel_requested = false;
                }
                Ok(TransitionOutcome::Transitioned)
            }

            // --- TradeFill on Submitting/Unknown/Acknowledged/PartiallyFilled (ADR-12) ---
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
                if let Some(existing) = &self.broker_order_id {
                    if existing != &broker_order_id {
                        return Ok(TransitionOutcome::AnomalyRequireHalt {
                            reason: format!(
                                "fill broker_order_id {broker_order_id} != bound {existing}"
                            ),
                        });
                    }
                }
                let max_qty = self.effective_max_quantity();
                if cumulative_filled == 0 || cumulative_filled > max_qty {
                    return Err(TransitionError::InvalidFillQuantity {
                        cumulative: cumulative_filled,
                        order_qty: max_qty,
                    });
                }
                if cumulative_filled <= self.filled_quantity {
                    return Ok(TransitionOutcome::IgnoredStale);
                }

                self.broker_order_id = Some(broker_order_id);
                // If fill exceeds old qty during an in-flight qty increase, broker already applied the increase.
                if cumulative_filled > self.quantity {
                    self.quantity = max_qty;
                }
                self.filled_quantity = cumulative_filled;
                self.updated_utc = now_utc;

                // Do NOT close as terminal Filled if an in-flight replace may increase qty above cumulative_filled!
                let pending_higher_qty = self
                    .in_flight
                    .pending_replace
                    .as_ref()
                    .and_then(|r| r.new_qty)
                    .is_some_and(|nq| nq > cumulative_filled);

                if cumulative_filled == self.quantity && !pending_higher_qty {
                    self.state = OrderState::Filled;
                    self.in_flight.clear_all();
                    self.cancel_requested = false;
                    Ok(TransitionOutcome::Transitioned)
                } else {
                    self.state = OrderState::PartiallyFilled;
                    if self.cancel_requested && !self.in_flight.pending_cancel {
                        self.in_flight.pending_cancel = true;
                        Ok(TransitionOutcome::TransitionedFireLatchedCancel)
                    } else {
                        Ok(TransitionOutcome::Transitioned)
                    }
                }
            }

            // --- Duplicate or anomalous TradeFill on terminal Filled / PartiallyCancelled (INT-5) ---
            (
                OrderState::Filled | OrderState::PartiallyCancelled,
                OrderEvent::TradeFill {
                    broker_order_id,
                    cumulative_filled,
                },
            ) => {
                let id_matches = self.broker_order_id.as_deref() == Some(broker_order_id.as_str());
                if id_matches && cumulative_filled <= self.filled_quantity {
                    Ok(TransitionOutcome::IgnoredStale)
                } else {
                    Ok(TransitionOutcome::AnomalyRequireHalt {
                        reason: format!(
                            "fill ({broker_order_id}, cum={cumulative_filled}) conflicts with terminal {:?} (filled={})",
                            self.state, self.filled_quantity
                        ),
                    })
                }
            }

            // --- TradeFill on dead Blocked / NotFilled -> ANOMALY + AUTO-HALT ---
            (
                OrderState::Blocked | OrderState::NotFilled,
                OrderEvent::TradeFill {
                    broker_order_id,
                    cumulative_filled,
                },
            ) => Ok(TransitionOutcome::AnomalyRequireHalt {
                reason: format!(
                    "live trade fill ({broker_order_id}, cum={cumulative_filled}) arrived on dead {:?}",
                    self.state
                ),
            }),

            // --- Late cancel/replace replies after order already terminated -> IgnoredStale ---
            (
                OrderState::Filled | OrderState::PartiallyCancelled | OrderState::NotFilled,
                OrderEvent::CancelRejected { .. }
                | OrderEvent::ReplaceAccepted { .. }
                | OrderEvent::ReplaceRejected { .. },
            ) => Ok(TransitionOutcome::IgnoredStale),

            // --- ClosedZeroFill from Submitting / Unknown / Acknowledged ---
            (
                OrderState::Submitting | OrderState::Unknown { .. } | OrderState::Acknowledged,
                OrderEvent::ClosedZeroFill {
                    broker_order_id,
                    plain_reason,
                    raw_reason,
                },
            ) => {
                if let (Some(existing), Some(incoming)) = (&self.broker_order_id, &broker_order_id)
                {
                    if existing != incoming {
                        return Ok(TransitionOutcome::AnomalyRequireHalt {
                            reason: format!(
                                "ClosedZeroFill broker_order_id {incoming} != bound {existing}"
                            ),
                        });
                    }
                }
                if let Some(id) = broker_order_id {
                    self.broker_order_id = Some(id);
                }
                self.state = OrderState::NotFilled;
                self.in_flight.clear_all();
                self.cancel_requested = false;
                self.reject_reason_plain = Some(plain_reason);
                self.reject_reason_raw = raw_reason;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            // Duplicate zero-fill close on NotFilled is harmless if ID matches (INT-5); mismatch is Anomaly!
            (
                OrderState::NotFilled,
                OrderEvent::ClosedZeroFill {
                    broker_order_id, ..
                },
            ) => {
                if let (Some(existing), Some(incoming)) = (&self.broker_order_id, &broker_order_id)
                {
                    if existing != incoming {
                        return Ok(TransitionOutcome::AnomalyRequireHalt {
                            reason: format!(
                                "ClosedZeroFill broker_order_id {incoming} != bound {existing}"
                            ),
                        });
                    }
                }
                Ok(TransitionOutcome::IgnoredStale)
            }
            // Never erase executed fills!
            (
                OrderState::PartiallyFilled | OrderState::Filled | OrderState::PartiallyCancelled,
                OrderEvent::ClosedZeroFill { .. },
            ) => Err(TransitionError::CannotEraseExecutedFills),

            // --- ClosedPartialCancelled (supports IOC direct from Submitting/Unknown/Ack, ADR-12) ---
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
                if let Some(existing) = &self.broker_order_id {
                    if existing != &broker_order_id {
                        return Ok(TransitionOutcome::AnomalyRequireHalt {
                            reason: format!(
                                "ClosedPartialCancelled broker_order_id {broker_order_id} != bound {existing}"
                            ),
                        });
                    }
                }
                let max_qty = self.effective_max_quantity();
                if cumulative_filled == 0 || cumulative_filled >= max_qty {
                    return Err(TransitionError::InvalidFillQuantity {
                        cumulative: cumulative_filled,
                        order_qty: max_qty,
                    });
                }
                // A terminal partial-cancel reporting fewer cumulative fills than already recorded
                // contradicts monotonic broker fills and could produce an invalid terminal state (e.g. 100/100).
                // Refuse to terminalize and route to anomaly/reconciliation instead.
                if cumulative_filled < self.filled_quantity {
                    return Ok(TransitionOutcome::AnomalyRequireHalt {
                        reason: format!(
                            "ClosedPartialCancelled reported cumulative_filled={cumulative_filled} < recorded filled_quantity={} (contradictory/stale close requires reconciliation)",
                            self.filled_quantity
                        ),
                    });
                }
                self.broker_order_id = Some(broker_order_id);
                // `cumulative_filled >= self.filled_quantity` and `0 < cumulative_filled < max_qty`,
                // so reconciling `quantity = max_qty` whenever `cumulative_filled >= self.quantity` guarantees
                // `0 < filled_quantity < quantity` strictly.
                if cumulative_filled >= self.quantity {
                    self.quantity = max_qty;
                }
                self.filled_quantity = cumulative_filled;
                debug_assert!(self.filled_quantity > 0 && self.filled_quantity < self.quantity);
                self.state = OrderState::PartiallyCancelled;
                self.in_flight.clear_all();
                self.cancel_requested = false;
                self.reject_reason_plain = Some(reason);
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }
            // Duplicate ClosedPartialCancelled on PartiallyCancelled is harmless if consistent (INT-5)
            (
                OrderState::PartiallyCancelled,
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id,
                    cumulative_filled,
                    ..
                },
            ) => {
                if self.broker_order_id.as_deref() == Some(broker_order_id.as_str())
                    && cumulative_filled <= self.filled_quantity
                {
                    Ok(TransitionOutcome::IgnoredStale)
                } else {
                    Ok(TransitionOutcome::AnomalyRequireHalt {
                        reason: format!(
                            "conflicting partial-cancel ({broker_order_id}, cum={cumulative_filled}) on PartiallyCancelled (filled={})",
                            self.filled_quantity
                        ),
                    })
                }
            }
            // PartialCancelled arriving on dead Blocked / NotFilled -> ANOMALY
            (
                OrderState::Blocked | OrderState::NotFilled,
                OrderEvent::ClosedPartialCancelled {
                    broker_order_id,
                    cumulative_filled,
                    ..
                },
            ) => Ok(TransitionOutcome::AnomalyRequireHalt {
                reason: format!(
                    "partial-cancel ({broker_order_id}, cum={cumulative_filled}) arrived on dead {:?}",
                    self.state
                ),
            }),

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
            Self::CancelRejected { .. } => "CancelRejected",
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
mod tests;
