//! The account and market state the Risk Gate judges orders against.

use super::broker_view::BrokerView;
use super::pnl::AccountPnl;
use crate::actor::AccountActorConfig;
use crate::clock::Now;
use crate::market_data::{InstrumentMaster, MarketHub};
use crate::reconciler::start_of_ist_day;
use chrono::{DateTime, Duration, Utc};
use om_broker::TickFreshness;
use om_domain::{Exchange, Money, Order, OrderState, RiskConfig};
use om_risk::{
    holdings_to_risk_summaries, ExecutionStateProvider, InstrumentMeta, RecentOrderSignature,
    RiskMarketSnapshot, RiskPortfolioSnapshot, SymbolPositionSummary, WorkingOrderSummary,
};
use om_storage::{Ledger, StorageError};
use rust_decimal::Decimal;
use std::sync::Arc;
use std::time::Instant;

/// Added to the `RSK-7` window when loading candidates. The gate makes the exact comparison.
const DUPLICATE_MARGIN_SECS: u64 = 5;

/// Portfolio as of one moment, with live prices.
///
/// Building one fails if any ledger read fails. Treating an unreadable order list as empty would
/// let two exits together reverse a position.
pub(super) struct AccountSnapshot {
    portfolio: RiskPortfolioSnapshot,
    hub: Arc<MarketHub>,
}

impl AccountSnapshot {
    pub(super) fn build(
        account: &AccountActorConfig,
        limits: &RiskConfig,
        ledger: &Ledger,
        view: &BrokerView,
        held_unknown_symbols: &[(Exchange, String)],
        hub: &Arc<MarketHub>,
        now: Now,
    ) -> Result<Self, StorageError> {
        let (account_id, mode) = (account.account_id.as_str(), account.mode);
        let master = hub.instruments();
        let open_orders = ledger.load_open_orders(account_id, mode)?;
        let pnl = AccountPnl::measure(view.positions(), hub);

        let mut held = held_unknown_symbols.to_vec();
        for order in &open_orders {
            let key = (order.exchange, order.tradingsymbol.clone());
            if matches!(order.state, OrderState::Unknown { escalated: true })
                && !held.contains(&key)
            {
                held.push(key);
            }
        }

        let portfolio = RiskPortfolioSnapshot {
            bod_capital: ledger
                .get_account(account_id)?
                .map_or(Money::ZERO, |a| a.bod_capital),
            is_halted: ledger.is_account_halted(account_id)?,
            held_unknown_symbols: held,
            realised_pnl: pnl.realised,
            unrealised_pnl: pnl.unrealised,
            margins: view.margins().cloned(),
            net_positions: position_summaries(view, &master),
            cnc_holdings: holdings_to_risk_summaries(view.holdings()),
            working_orders: open_orders
                .iter()
                .filter_map(|o| working_order(o, hub, &master, now))
                .collect(),
            orders_today_count: ledger.count_orders_since(
                account_id,
                mode,
                start_of_ist_day(now.utc),
            )?,
            recent_orders: recent_orders(account, limits, ledger, now.utc)?,
        };
        Ok(Self {
            portfolio,
            hub: Arc::clone(hub),
        })
    }
}

impl ExecutionStateProvider for AccountSnapshot {
    fn portfolio_snapshot(&self, _now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        self.portfolio.clone()
    }

    fn market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot {
        self.hub
            .risk_market_snapshot(exchange, tradingsymbol, now_utc, now_mono)
    }

    fn instrument_meta(&self, exchange: Exchange, tradingsymbol: &str) -> Option<InstrumentMeta> {
        self.hub.instrument_meta(exchange, tradingsymbol)
    }
}

/// State for commands that are never judged by the Risk Gate, that is, cancels. They must work even
/// when the ledger is unreadable. Anything that did ask would be told the account is halted.
pub(super) struct NoRiskState;

impl ExecutionStateProvider for NoRiskState {
    fn portfolio_snapshot(&self, _now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        RiskPortfolioSnapshot {
            bod_capital: Money::ZERO,
            is_halted: true,
            held_unknown_symbols: Vec::new(),
            realised_pnl: Money::ZERO,
            unrealised_pnl: Money::ZERO,
            margins: None,
            net_positions: Vec::new(),
            cnc_holdings: Vec::new(),
            working_orders: Vec::new(),
            orders_today_count: 0,
            recent_orders: Vec::new(),
        }
    }

    fn market_snapshot(
        &self,
        _exchange: Exchange,
        _tradingsymbol: &str,
        _now_utc: DateTime<Utc>,
        _now_mono: Instant,
    ) -> RiskMarketSnapshot {
        RiskMarketSnapshot {
            last_price: None,
            tick_freshness: TickFreshness::NoTickReceived,
        }
    }
}

/// Underlying and multiplier for something already held or working. Without contract data it counts
/// at face value under its own name; new orders in it are refused elsewhere.
fn underlying_and_multiplier(
    master: &InstrumentMaster,
    exchange: Exchange,
    tradingsymbol: &str,
) -> (String, Decimal) {
    match master.meta(exchange, tradingsymbol) {
        Some(meta) => (meta.underlying, meta.contract_multiplier),
        None => (tradingsymbol.to_string(), Decimal::ONE),
    }
}

fn position_summaries(view: &BrokerView, master: &InstrumentMaster) -> Vec<SymbolPositionSummary> {
    view.positions()
        .iter()
        .filter(|p| p.quantity != 0)
        .map(|p| {
            let (underlying, multiplier) =
                underlying_and_multiplier(master, p.exchange, &p.tradingsymbol);
            let quantity = Decimal::from(p.quantity.unsigned_abs());
            SymbolPositionSummary {
                exchange: p.exchange,
                tradingsymbol: p.tradingsymbol.clone(),
                underlying,
                product: p.product,
                net_qty: p.quantity,
                exposure: Money::new(p.last_price.as_decimal() * quantity * multiplier),
            }
        })
        .collect()
}

/// An order that could still execute, with the largest exposure it could add.
fn working_order(
    order: &Order,
    hub: &MarketHub,
    master: &InstrumentMaster,
    now: Now,
) -> Option<WorkingOrderSummary> {
    let could_execute = !order.state.is_terminal() && order.state != OrderState::Draft;
    let max_remaining_qty = order.max_remaining_quantity();
    if !could_execute || max_remaining_qty == 0 {
        return None;
    }
    let (underlying, multiplier) =
        underlying_and_multiplier(master, order.exchange, &order.tradingsymbol);
    let reserved_by_modify = order
        .in_flight
        .pending_replace
        .as_ref()
        .map(|r| r.reserved_exposure)
        .filter(|m| m.as_decimal() > Decimal::ZERO);
    let reserved_exposure = reserved_by_modify.unwrap_or_else(|| {
        let price = order.price.or(order.trigger_price).or_else(|| {
            hub.risk_market_snapshot(order.exchange, &order.tradingsymbol, now.utc, now.mono)
                .last_price
        });
        let price = price.map_or(Decimal::ZERO, |p| p.as_decimal());
        Money::new(price * Decimal::from(max_remaining_qty) * multiplier)
    });
    Some(WorkingOrderSummary {
        internal_id: order.internal_id,
        exchange: order.exchange,
        tradingsymbol: order.tradingsymbol.clone(),
        underlying,
        side: order.side,
        product: order.product,
        max_remaining_qty,
        reserved_exposure,
    })
}

/// Orders recent enough to be a duplicate under `RSK-7`.
fn recent_orders(
    account: &AccountActorConfig,
    limits: &RiskConfig,
    ledger: &Ledger,
    now_utc: DateTime<Utc>,
) -> Result<Vec<RecentOrderSignature>, StorageError> {
    let window_secs = limits.duplicate_order_window_secs + DUPLICATE_MARGIN_SECS;
    let since = now_utc - Duration::seconds(window_secs as i64);
    let sent = ledger.submissions_since(&account.account_id, account.mode, since)?;
    Ok(sent
        .into_iter()
        .map(|o| RecentOrderSignature {
            internal_id: o.internal_id,
            request_id: o.request_id,
            exchange: o.exchange,
            tradingsymbol: o.tradingsymbol,
            side: o.side,
            quantity: o.quantity,
            submitted_utc: o.submitted_utc,
        })
        .collect())
}
