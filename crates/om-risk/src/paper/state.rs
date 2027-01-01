//! In-memory Paper Engine state and its lookup indexes (`NFR-3`).

use super::matching::QuoteBook;
use super::persistence::SaveTarget;
use super::{PaperEngineConfig, PaperExecutionEvent, PaperFault, PaperFillEvent};
use chrono::{DateTime, Utc};
use om_broker::{BrokerTradeSnapshot, HoldingSnapshot, MarketCalendar, PositionEntry};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Exchange, MarketProtection, Money, OrderType, Price,
    Product, Side, Validity,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PaperOrder {
    pub(super) broker_order_id: String,
    pub(super) client_tag: String,
    pub(super) exchange: Exchange,
    pub(super) tradingsymbol: String,
    pub(super) instrument_token: u64,
    pub(super) is_option: bool,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) contract_multiplier: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) tick_size: Decimal,
    pub(super) side: Side,
    pub(super) product: Product,
    pub(super) order_type: OrderType,
    pub(super) validity: Validity,
    pub(super) quantity: u64,
    pub(super) filled_quantity: u64,
    pub(super) price: Option<Price>,
    pub(super) trigger_price: Option<Price>,
    pub(super) market_protection: Option<MarketProtection>,
    pub(super) triggered: bool,
    pub(super) status: BrokerOrderStatus,
    pub(super) status_message: Option<String>,
    pub(super) mod_count: u8,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) brokerage_charged_so_far: Decimal,
    pub(super) created_utc: DateTime<Utc>,
    pub(super) expires_utc: Option<DateTime<Utc>>,
}

impl PaperOrder {
    pub(super) fn remaining(&self) -> u64 {
        self.quantity.saturating_sub(self.filled_quantity)
    }

    pub(super) fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            BrokerOrderStatus::Complete
                | BrokerOrderStatus::Cancelled
                | BrokerOrderStatus::Rejected
        )
    }

    pub(super) fn to_snapshot(&self) -> BrokerOrderSnapshot {
        BrokerOrderSnapshot {
            broker_order_id: self.broker_order_id.clone(),
            parent_order_id: None,
            tag: Some(self.client_tag.clone()),
            exchange: self.exchange,
            tradingsymbol: self.tradingsymbol.clone(),
            side: self.side,
            product: self.product,
            order_type: self.order_type,
            quantity: self.quantity,
            filled_quantity: self.filled_quantity,
            price: self.price,
            trigger_price: self.trigger_price,
            status: self.status.clone(),
            status_message: self.status_message.clone(),
            order_timestamp_utc: self.created_utc,
        }
    }
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SymbolKey {
    pub(super) exchange: Exchange,
    pub(super) tradingsymbol: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PositionKey {
    pub(super) exchange: Exchange,
    pub(super) tradingsymbol: String,
    pub(super) product: Product,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PaperPosition {
    pub(super) exchange: Exchange,
    pub(super) tradingsymbol: String,
    pub(super) instrument_token: u64,
    pub(super) product: Product,
    pub(super) is_option: bool,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) contract_multiplier: Decimal,
    pub(super) quantity: i64,
    pub(super) average_price: Price,
    pub(super) last_price: Price,
    pub(super) realised_pnl: Money,
    /// Delivery shares sold out of holdings through this row. They were owned before the day's
    /// trading, so they are reported as overnight quantity, which keeps
    /// `quantity - overnight_quantity` equal to what was traded.
    #[serde(default)]
    pub(super) sold_from_holdings: u64,
}

impl PaperPosition {
    pub(super) fn unrealised_pnl(&self) -> Money {
        if self.quantity == 0 {
            return Money::ZERO;
        }
        let diff = self.last_price.as_decimal() - self.average_price.as_decimal();
        Money::new((diff * Decimal::from(self.quantity) * self.contract_multiplier).round_dp(2))
    }

    pub(super) fn to_entry(&self) -> PositionEntry {
        let unrealised = self.unrealised_pnl();
        PositionEntry {
            exchange: self.exchange,
            tradingsymbol: self.tradingsymbol.clone(),
            instrument_token: self.instrument_token,
            product: self.product,
            quantity: self.quantity,
            overnight_quantity: self.sold_from_holdings as i64,
            average_price: self.average_price,
            last_price: self.last_price,
            realised_pnl: self.realised_pnl,
            unrealised_pnl: unrealised,
            total_pnl: self.realised_pnl + unrealised,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RegisteredInstrument {
    pub(super) token: u64,
    pub(super) is_option: bool,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) tick_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(super) contract_multiplier: Decimal,
}

pub(super) struct PaperState {
    pub(super) config: PaperEngineConfig,
    pub(super) calendar: MarketCalendar,
    pub(super) save_target: Option<SaveTarget>,
    pub(super) now_utc: DateTime<Utc>,
    pub(super) next_order_seq: u64,
    pub(super) next_trade_seq: u64,
    pub(super) instruments: HashMap<SymbolKey, RegisteredInstrument>,
    /// Single authoritative remaining-liquidity book per symbol (`P1-C`).
    pub(super) quote_books: HashMap<SymbolKey, QuoteBook>,
    pub(super) orders: Vec<PaperOrder>,
    /// NFR-3 index: ONLY active order indices grouped by symbol.
    pub(super) active_orders_by_symbol: HashMap<SymbolKey, Vec<usize>>,
    /// NFR-3 index: ONLY active orders with an expiry timestamp (`Day` or `TtlMinutes`).
    pub(super) expiring_orders: BTreeMap<DateTime<Utc>, Vec<usize>>,
    pub(super) trades: Vec<BrokerTradeSnapshot>,
    pub(super) fill_events: Vec<PaperFillEvent>,
    pub(super) event_queue: VecDeque<PaperExecutionEvent>,
    pub(super) positions: HashMap<PositionKey, PaperPosition>,
    /// NFR-3 index: position keys grouped by symbol for O(1) MTM updates on tick!
    pub(super) positions_by_symbol: HashMap<SymbolKey, Vec<PositionKey>>,
    pub(super) holdings: Vec<HoldingSnapshot>,
    pub(super) total_charges: Money,
    pub(super) equity_cash: Money,
    pub(super) commodity_cash: Option<Money>,
    pub(super) place_faults: VecDeque<PaperFault>,
    pub(super) modify_faults: VecDeque<PaperFault>,
    pub(super) cancel_faults: VecDeque<PaperFault>,
}

impl PaperState {
    pub(super) fn index_active_order(&mut self, idx: usize) {
        let ord = &self.orders[idx];
        if ord.is_terminal() {
            return;
        }
        let key = SymbolKey {
            exchange: ord.exchange,
            tradingsymbol: ord.tradingsymbol.clone(),
        };
        let list = self.active_orders_by_symbol.entry(key).or_default();
        if !list.contains(&idx) {
            list.push(idx);
        }
        if let Some(exp) = ord.expires_utc {
            let exp_list = self.expiring_orders.entry(exp).or_default();
            if !exp_list.contains(&idx) {
                exp_list.push(idx);
            }
        }
    }

    pub(super) fn remove_from_active_indexes(&mut self, idx: usize) {
        let ord = &self.orders[idx];
        let key = SymbolKey {
            exchange: ord.exchange,
            tradingsymbol: ord.tradingsymbol.clone(),
        };
        if let Some(list) = self.active_orders_by_symbol.get_mut(&key) {
            list.retain(|&i| i != idx);
            if list.is_empty() {
                self.active_orders_by_symbol.remove(&key);
            }
        }
        if let Some(exp) = ord.expires_utc {
            if let Some(list) = self.expiring_orders.get_mut(&exp) {
                list.retain(|&i| i != idx);
                if list.is_empty() {
                    self.expiring_orders.remove(&exp);
                }
            }
        }
    }

    pub(super) fn rebuild_indexes(&mut self) {
        self.active_orders_by_symbol.clear();
        self.expiring_orders.clear();
        for idx in 0..self.orders.len() {
            if !self.orders[idx].is_terminal() {
                self.index_active_order(idx);
            }
        }
        self.positions_by_symbol.clear();
        for pkey in self.positions.keys() {
            let skey = SymbolKey {
                exchange: pkey.exchange,
                tradingsymbol: pkey.tradingsymbol.clone(),
            };
            self.positions_by_symbol
                .entry(skey)
                .or_default()
                .push(pkey.clone());
        }
    }
}
