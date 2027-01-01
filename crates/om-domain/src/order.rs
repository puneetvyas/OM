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

    /// Worst-case remaining executable quantity for risk checks (R4-4, ADR-11).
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

            // --- Late BrokerAcknowledged on NotFilled (Must Fix #1) ---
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

            // --- Late HTTP timeout after WS already advanced state past Submitting (Should Fix #3) ---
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

            // --- Live order Cancel -> pending_cancel overlay (orthogonal to pending_replace! Blocker #5) ---
            (OrderState::Acknowledged | OrderState::PartiallyFilled, OrderEvent::RequestCancel) => {
                if self.in_flight.pending_cancel {
                    return Err(TransitionError::PendingOpActive("PendingCancel"));
                }
                self.in_flight.pending_cancel = true;
                self.cancel_requested = true;
                self.updated_utc = now_utc;
                Ok(TransitionOutcome::Transitioned)
            }

            // --- CancelRejected on live order clears ONLY pending_cancel (Blocker #4) ---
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

            // --- ReplaceAccepted: validate params, clear ONLY pending_replace (keep pending_cancel! Blocker #5) ---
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

            // --- ReplaceRejected: clear ONLY pending_replace (keep pending_cancel! Blocker #5); promote if filled == old_qty (Blocker #3) ---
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

                // Blocker #3: if 100/100 filled while 100->120 replace was in flight and replace failed, NOW close as Filled!
                if self.filled_quantity == self.quantity && self.filled_quantity > 0 {
                    self.state = OrderState::Filled;
                    self.in_flight.clear_all();
                    self.cancel_requested = false;
                }
                Ok(TransitionOutcome::Transitioned)
            }

            // --- TradeFill on Submitting/Unknown/Acknowledged/PartiallyFilled (Blocker #3 + ADR-12) ---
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

                // Blocker #3: do NOT close as terminal Filled if an in-flight replace may increase qty above cumulative_filled!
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

            // --- Duplicate or anomalous TradeFill on terminal Filled / PartiallyCancelled (Blocker #6, INT-5) ---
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

            // --- TradeFill on dead Blocked / NotFilled -> ANOMALY + AUTO-HALT (Blocker #1) ---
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

            // --- Late cancel/replace replies after order already terminated -> IgnoredStale (Should Fix #3) ---
            (
                OrderState::Filled | OrderState::PartiallyCancelled | OrderState::NotFilled,
                OrderEvent::CancelRejected { .. }
                | OrderEvent::ReplaceAccepted { .. }
                | OrderEvent::ReplaceRejected { .. },
            ) => Ok(TransitionOutcome::IgnoredStale),

            // --- ClosedZeroFill from Submitting / Unknown / Acknowledged (Blocker #2 + Must Fix #2) ---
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

            // --- ClosedPartialCancelled (supports IOC direct from Submitting/Unknown/Ack, ADR-12 + Must Fix #2) ---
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
                // R6-1: A terminal partial-cancel reporting fewer cumulative fills than already recorded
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
                // R4-2 / R5 / R6-1: `cumulative_filled >= self.filled_quantity` and `0 < cumulative_filled < max_qty`,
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
mod tests {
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
    fn blocker_1_late_ack_on_dead_order_returns_anomaly_not_stale() {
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
    fn blocker_2_zero_fill_close_accepted_from_submitting_and_unknown() {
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
            // Round 2 Must Fix #1: late HTTP 200 ACK with the SAME bound broker_order_id is an ordinary race -> IgnoredStale!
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
    fn round2_must_fix_2_mismatched_close_cannot_kill_live_order() {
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
    fn blocker_3_fills_racing_with_qty_increase_replace() {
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
        // R4-4: remaining_quantity() is 0 against old qty, while max_remaining_quantity() exposes the 20 at risk!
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

        // R4-2: 100 -> PendingReplace(120) -> ClosedPartialCancelled(110) must reconcile quantity to 120!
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

        // R6-1: 100 -> PendingReplace(120) -> TradeFill(100) -> stale ClosedPartialCancelled(90)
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
    fn blocker_4_and_5_cancel_rejected_and_orthogonal_pending_ops() {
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
    fn blocker_6_duplicate_final_fill_returns_ignored_stale() {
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
                (
                    PartiallyFilled,
                    "BrokerAcknowledged" | "SubmissionAmbiguous" | "TradeFill(40)",
                ) => Expect::Stale,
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
                (
                    Blocked,
                    "BrokerAcknowledged" | "TradeFill(40)" | "ClosedPartialCancelled(40)",
                ) => Expect::Anomaly,
                // NotFilled here has broker_order_id = Some("B-1"), matching event's "B-1" -> IgnoredStale (Must Fix #1).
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
}
