//! The terms of a modify, and the only conversions of them.
//!
//! The Risk Gate, the saved order, the broker request and reconciliation all read from one
//! [`ModificationTerms`]. Each conversion names every field, so a new order attribute does not
//! compile until every consumer handles it.

use super::ReplaceOrderCommand;
use crate::gate::{RiskAction, RiskEvaluationRequest};
use om_broker::ModifyOrderRequest;
use om_domain::{
    BrokerOrderSnapshot, MarketProtection, Money, Order, OrderEvent, OrderType, Price,
    ReplaceTerms, Validity,
};
use rust_decimal::Decimal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ModificationTerms {
    order_type: OrderType,
    validity: Validity,
    quantity: u64,
    price: Option<Price>,
    trigger_price: Option<Price>,
    market_protection: Option<MarketProtection>,
}

impl ModificationTerms {
    pub fn requested(cmd: &ReplaceOrderCommand) -> Self {
        Self {
            order_type: cmd.new_order_type,
            validity: cmd.new_validity,
            quantity: cmd.new_quantity,
            price: cmd.new_price,
            trigger_price: cmd.new_trigger_price,
            market_protection: cmd.new_market_protection,
        }
    }

    /// The terms the order carries now.
    pub fn current(order: &Order) -> Self {
        Self {
            order_type: order.order_type,
            validity: order.validity,
            quantity: order.quantity,
            price: order.price,
            trigger_price: order.trigger_price,
            market_protection: order.market_protection,
        }
    }

    /// The terms of a saved modify whose result is not known yet.
    pub fn pending(order: &Order) -> Option<Self> {
        let pending = order.in_flight.pending_replace.as_ref()?;
        let terms = pending.new_terms.unwrap_or(ReplaceTerms {
            order_type: order.order_type,
            validity: order.validity,
            market_protection: order.market_protection,
        });
        Some(Self {
            order_type: terms.order_type,
            validity: terms.validity,
            quantity: pending.new_qty.unwrap_or(order.quantity),
            price: pending.new_price,
            trigger_price: pending.new_trigger_price,
            market_protection: terms.market_protection,
        })
    }

    pub fn risk_request(&self, order: &Order, cmd: &ReplaceOrderCommand) -> RiskEvaluationRequest {
        let Self {
            order_type,
            validity,
            quantity,
            price,
            trigger_price,
            market_protection,
        } = *self;
        RiskEvaluationRequest {
            internal_id: order.internal_id,
            request_id: order.request_id.clone(),
            account_id: order.account_id.clone(),
            mode: order.mode,
            source: order.source.clone(),
            role: order.role,
            exchange: order.exchange,
            tradingsymbol: order.tradingsymbol.clone(),
            instrument_token: order.instrument_token,
            underlying: cmd.underlying.clone(),
            is_option: cmd.is_option,
            contract_multiplier: cmd.contract_multiplier,
            side: order.side,
            product: order.product,
            order_type,
            validity,
            quantity,
            price,
            trigger_price,
            planned_stop_price: None,
            market_protection,
            estimated_order_margin: cmd.estimated_new_margin,
            action: RiskAction::ModifyOrder {
                existing_quantity: order.quantity,
                existing_filled_quantity: order.filled_quantity,
                existing_mod_count: order.mod_count,
                existing_reserved_exposure: cmd.existing_reserved_exposure,
                existing_reserved_margin: cmd.existing_reserved_margin,
            },
            overrides: cmd.overrides.clone(),
            now_utc: cmd.now_utc,
        }
    }

    /// Saved before the broker call, so a lost reply can be reconciled after a restart.
    pub fn request_event(&self, reserved_exposure: Money, max_modifications: u8) -> OrderEvent {
        let Self {
            order_type,
            validity,
            quantity,
            price,
            trigger_price,
            market_protection,
        } = *self;
        OrderEvent::RequestReplace {
            new_price: price,
            new_trigger_price: trigger_price,
            new_qty: Some(quantity),
            new_terms: Some(ReplaceTerms {
                order_type,
                validity,
                market_protection,
            }),
            reserved_exposure,
            max_modifications,
        }
    }

    /// Order type, validity and protection come from the pending request saved with the order.
    pub fn accepted_event(&self) -> OrderEvent {
        OrderEvent::ReplaceAccepted {
            price: self.price,
            trigger_price: self.trigger_price,
            qty: self.quantity,
        }
    }

    pub fn broker_request(&self, order: &Order, broker_order_id: String) -> ModifyOrderRequest {
        let Self {
            order_type,
            validity,
            quantity,
            price,
            trigger_price,
            market_protection,
        } = *self;
        ModifyOrderRequest {
            internal_id: Some(order.internal_id),
            broker_order_id,
            source: order.source.clone(),
            order_type,
            validity,
            quantity,
            price,
            trigger_price,
            market_protection,
            confirm: true,
        }
    }

    /// Whether the broker's order carries these terms, as far as its snapshot can show.
    pub fn shown_by(&self, broker: &BrokerOrderSnapshot) -> bool {
        let Self {
            order_type,
            validity: _, // not in the broker snapshot
            quantity,
            price,
            trigger_price,
            market_protection: _, // not in the broker snapshot
        } = *self;
        broker.order_type == order_type
            && broker.quantity == quantity
            && same_price(broker.price, price)
            && same_price(broker.trigger_price, trigger_price)
    }
}

/// Brokers report an absent price as zero.
fn same_price(a: Option<Price>, b: Option<Price>) -> bool {
    let value = |p: Option<Price>| p.map_or(Decimal::ZERO, |p| p.as_decimal());
    value(a) == value(b)
}
