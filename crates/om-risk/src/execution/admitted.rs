//! The one representation of an approved order that may sit in the queue and reach the broker.

use super::DequeueDropReason;
use crate::gate::{ApprovedOrder, RiskEvaluationRequest};
use chrono::{DateTime, Duration, Utc};
use om_broker::PlaceOrderRequest;
use om_domain::{
    Exchange, MarketProtection, Order, OrderRole, OrderSource, OrderState, OrderType, Price,
    Product, Side, TradingMode, Validity,
};
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

/// Everything about an order that the Risk Gate judges and the broker executes.
#[derive(Debug, PartialEq, Eq)]
struct OrderTerms<'a> {
    internal_id: Uuid,
    account_id: &'a str,
    mode: TradingMode,
    source: &'a OrderSource,
    role: OrderRole,
    exchange: Exchange,
    tradingsymbol: &'a str,
    instrument_token: u64,
    side: Side,
    product: Product,
    order_type: OrderType,
    validity: Validity,
    quantity: u64,
    price: Option<Price>,
    trigger_price: Option<Price>,
    market_protection: Option<MarketProtection>,
}

impl<'a> From<&'a Order> for OrderTerms<'a> {
    fn from(o: &'a Order) -> Self {
        Self {
            internal_id: o.internal_id,
            account_id: &o.account_id,
            mode: o.mode,
            source: &o.source,
            role: o.role,
            exchange: o.exchange,
            tradingsymbol: &o.tradingsymbol,
            instrument_token: o.instrument_token,
            side: o.side,
            product: o.product,
            order_type: o.order_type,
            validity: o.validity,
            quantity: o.quantity,
            price: o.price,
            trigger_price: o.trigger_price,
            market_protection: o.market_protection,
        }
    }
}

impl<'a> From<&'a RiskEvaluationRequest> for OrderTerms<'a> {
    fn from(r: &'a RiskEvaluationRequest) -> Self {
        Self {
            internal_id: r.internal_id,
            account_id: &r.account_id,
            mode: r.mode,
            source: &r.source,
            role: r.role,
            exchange: r.exchange,
            tradingsymbol: &r.tradingsymbol,
            instrument_token: r.instrument_token,
            side: r.side,
            product: r.product,
            order_type: r.order_type,
            validity: r.validity,
            quantity: r.quantity,
            price: r.price,
            trigger_price: r.trigger_price,
            market_protection: r.market_protection,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("order {internal_id} does not match its risk approval: {detail}")]
pub struct AdmissionMismatch {
    pub internal_id: Uuid,
    pub detail: String,
}

/// An approval bound to the persisted `RiskCheck` order it was given for.
///
/// Both halves are private and only readable, so the quantity the gate approved is the quantity
/// the broker receives. Nothing outside `om-risk` can name this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedOrder {
    approved: ApprovedOrder,
    order: Order,
}

impl AdmittedOrder {
    /// Binds an approval to its persisted order, refusing any difference in terms.
    pub fn bind(approved: ApprovedOrder, order: Order) -> Result<Self, AdmissionMismatch> {
        if order.state != OrderState::RiskCheck {
            return Err(AdmissionMismatch {
                internal_id: order.internal_id,
                detail: format!("expected RiskCheck, found {:?}", order.state),
            });
        }
        if OrderTerms::from(&order) != OrderTerms::from(approved.request()) {
            return Err(AdmissionMismatch {
                internal_id: order.internal_id,
                detail: "persisted terms differ from approved terms".into(),
            });
        }
        Ok(Self { approved, order })
    }

    pub fn internal_id(&self) -> Uuid {
        self.order.internal_id
    }

    pub fn approved(&self) -> &ApprovedOrder {
        &self.approved
    }

    pub fn order(&self) -> &Order {
        &self.order
    }

    /// Gives up the right to dispatch and returns the plain order, for blocking it.
    pub fn into_order(self) -> Order {
        self.order
    }

    /// Checks the queue deadline: the one fixed at approval, or the current policy if shorter.
    ///
    /// Expires on either clock: monotonic time misses sleep, and wall time can be stepped back.
    pub fn check_deadline(
        &self,
        policy_ttl_secs: u64,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<(), DequeueDropReason> {
        let fixed = self.approved.constraints();
        let ttl =
            (fixed.expires_utc - fixed.approved_utc).min(Duration::seconds(policy_ttl_secs as i64));
        let utc = now_utc - fixed.approved_utc;
        let mono = now_mono
            .checked_duration_since(self.approved.approved_mono())
            .and_then(|d| Duration::from_std(d).ok());
        if mono.is_some_and(|d| d <= ttl) && utc <= ttl {
            return Ok(());
        }
        Err(DequeueDropReason::QueueTtlExpired {
            elapsed_ms: mono
                .map_or(-1, |d| d.num_milliseconds())
                .max(utc.num_milliseconds()),
            ttl_secs: ttl.num_seconds().max(0) as u64,
        })
    }

    /// Checks that the ledger still holds exactly the order that was approved.
    pub fn verify_persisted(&self, persisted: &Order) -> Result<(), String> {
        if persisted.state != OrderState::RiskCheck {
            return Err(format!("ledger state is {:?}", persisted.state));
        }
        if persisted.version != self.order.version {
            return Err(format!(
                "ledger version {} != approved version {}",
                persisted.version, self.order.version
            ));
        }
        if OrderTerms::from(persisted) != OrderTerms::from(&self.order)
            || persisted.client_tag != self.order.client_tag
        {
            return Err("ledger terms differ from approved terms".into());
        }
        Ok(())
    }

    /// The only place in the crate that builds a live placement request.
    pub fn place_request(&self) -> PlaceOrderRequest {
        let o = &self.order;
        PlaceOrderRequest {
            internal_id: o.internal_id,
            client_tag: o.client_tag.clone(),
            source: o.source.clone(),
            exchange: o.exchange,
            tradingsymbol: o.tradingsymbol.clone(),
            side: o.side,
            product: o.product,
            order_type: o.order_type,
            validity: o.validity,
            quantity: o.quantity,
            price: o.price,
            trigger_price: o.trigger_price,
            market_protection: o.market_protection,
            confirm: true,
        }
    }
}
