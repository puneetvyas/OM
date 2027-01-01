//! Fail-closed portfolio & market snapshot builder for [`ExecutionStateProvider`] (`P0-2`, `P1`).

use crate::market_hub::MarketHub;
use crate::reconciler::aggregate_positions_pnl;
use chrono::{DateTime, Duration, TimeZone, Utc};
use om_broker::{ist_offset, HoldingSnapshot, MarginsSnapshot, PositionsSnapshot};
use om_domain::{Exchange, Money, OrderState, TradingMode};
use om_risk::{
    holdings_to_risk_summaries, ExecutionStateProvider, InstrumentMeta, RecentOrderSignature,
    RiskMarketSnapshot, RiskPortfolioSnapshot, SymbolPositionSummary, WorkingOrderSummary,
};
use om_storage::{Ledger, StorageError};
use rust_decimal::Decimal;
use std::time::Instant;

pub(crate) struct ActorSnapshotCache {
    pub bod_capital: Money,
    pub is_halted: bool,
    pub held_unknown_symbols: Vec<(Exchange, String)>,
    pub positions: PositionsSnapshot,
    pub holdings: Vec<HoldingSnapshot>,
    pub margins: Option<MarginsSnapshot>,
    pub working_orders: Vec<WorkingOrderSummary>,
    pub orders_today_count: u32,
    pub recent_orders: Vec<RecentOrderSignature>,
}

pub(crate) struct ActorStateProvider<'a> {
    pub cache: &'a ActorSnapshotCache,
    pub hub: &'a MarketHub,
}

impl ExecutionStateProvider for ActorStateProvider<'_> {
    fn portfolio_snapshot(&self, _now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot {
        let (realised_pnl, unrealised_pnl) = aggregate_positions_pnl(&self.cache.positions.net);
        let net_positions: Vec<SymbolPositionSummary> = self
            .cache
            .positions
            .net
            .iter()
            .filter(|p| p.quantity != 0)
            .map(|p| {
                let meta = self.hub.instrument_meta(p.exchange, &p.tradingsymbol);
                let underlying = meta
                    .as_ref()
                    .map(|m| m.underlying.clone())
                    .unwrap_or_else(|| p.tradingsymbol.clone());
                let mult = meta
                    .as_ref()
                    .map(|m| m.contract_multiplier)
                    .unwrap_or(Decimal::ONE);
                let exposure = Money::new(
                    p.last_price.as_decimal() * Decimal::from(p.quantity.unsigned_abs()) * mult,
                );
                SymbolPositionSummary {
                    exchange: p.exchange,
                    tradingsymbol: p.tradingsymbol.clone(),
                    underlying,
                    product: p.product,
                    net_qty: p.quantity,
                    exposure,
                }
            })
            .collect();

        let cnc_holdings = holdings_to_risk_summaries(&self.cache.holdings);

        RiskPortfolioSnapshot {
            bod_capital: self.cache.bod_capital,
            is_halted: self.cache.is_halted,
            held_unknown_symbols: self.cache.held_unknown_symbols.clone(),
            realised_pnl,
            unrealised_pnl,
            margins: self.cache.margins.clone(),
            net_positions,
            cnc_holdings,
            working_orders: self.cache.working_orders.clone(),
            orders_today_count: self.cache.orders_today_count,
            recent_orders: self.cache.recent_orders.clone(),
        }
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

/// Inputs for building a fail-closed [`ActorSnapshotCache`].
pub(crate) struct SnapshotInputs<'a> {
    pub account_id: &'a str,
    pub mode: TradingMode,
    pub ledger: &'a Ledger,
    pub hub: &'a MarketHub,
    pub positions: &'a PositionsSnapshot,
    pub holdings: &'a [HoldingSnapshot],
    pub margins: Option<&'a MarginsSnapshot>,
    pub held_unknown_symbols: &'a [(Exchange, String)],
    pub now_utc: DateTime<Utc>,
}

/// Builds an [`ActorSnapshotCache`] fail-closed (`P1`): any SQLite ledger read failure returns
/// `Err(StorageError)` instead of pretending there are 0 open orders or 0 orders today!
pub(crate) fn build_snapshot_cache(
    inputs: SnapshotInputs<'_>,
) -> Result<ActorSnapshotCache, StorageError> {
    let bod_capital = inputs
        .ledger
        .get_account(inputs.account_id)?
        .map(|a| a.bod_capital)
        .unwrap_or(Money::ZERO);
    let is_halted = inputs.ledger.is_account_halted(inputs.account_id)?;

    // Fail-closed: never swallow ledger read errors into an empty working-order list (`P1`).
    let open_orders = inputs
        .ledger
        .load_open_orders(inputs.account_id, inputs.mode)?;

    let mut held = inputs.held_unknown_symbols.to_vec();
    let mut working_orders = Vec::new();
    for o in &open_orders {
        if matches!(o.state, OrderState::Unknown { escalated: true }) {
            held.push((o.exchange, o.tradingsymbol.clone()));
        }
        if matches!(
            o.state,
            OrderState::RiskCheck
                | OrderState::Submitting
                | OrderState::Unknown { .. }
                | OrderState::Acknowledged
                | OrderState::PartiallyFilled
        ) {
            let max_rem = o.max_remaining_quantity();
            if max_rem > 0 {
                let meta = inputs.hub.instrument_meta(o.exchange, &o.tradingsymbol);
                let underlying = meta
                    .as_ref()
                    .map(|m| m.underlying.clone())
                    .unwrap_or_else(|| o.tradingsymbol.clone());
                let mult = meta
                    .as_ref()
                    .map(|m| m.contract_multiplier)
                    .unwrap_or(Decimal::ONE);
                let ref_price = o
                    .price
                    .or(o.trigger_price)
                    .or_else(|| {
                        inputs
                            .hub
                            .risk_market_snapshot(
                                o.exchange,
                                &o.tradingsymbol,
                                inputs.now_utc,
                                Instant::now(),
                            )
                            .last_price
                    })
                    .map(|p| p.as_decimal())
                    .unwrap_or(Decimal::ZERO);
                let reserved = o
                    .in_flight
                    .pending_replace
                    .as_ref()
                    .map(|pr| pr.reserved_exposure)
                    .filter(|m| m.as_decimal() > Decimal::ZERO)
                    .unwrap_or_else(|| Money::new(ref_price * Decimal::from(max_rem) * mult));
                working_orders.push(WorkingOrderSummary {
                    internal_id: o.internal_id,
                    exchange: o.exchange,
                    tradingsymbol: o.tradingsymbol.clone(),
                    underlying,
                    side: o.side,
                    product: o.product,
                    max_remaining_qty: max_rem,
                    reserved_exposure: reserved,
                });
            }
        }
    }
    held.sort_by(|a, b| {
        format!("{:?}", a.0)
            .cmp(&format!("{:?}", b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    held.dedup();

    // IST midnight boundary for RSK-9 daily order count (fail-closed on SQLite error).
    let ist = ist_offset();
    let today_ist = inputs.now_utc.with_timezone(&ist).date_naive();
    let start_of_day_utc = ist
        .from_local_datetime(&today_ist.and_hms_opt(0, 0, 0).expect("valid midnight"))
        .single()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or(inputs.now_utc - Duration::hours(24));

    let orders_today_count =
        inputs
            .ledger
            .count_orders_since(inputs.account_id, inputs.mode, start_of_day_utc)?;

    let recent_cutoff = inputs.now_utc - Duration::seconds(10);
    let recent_orders: Vec<RecentOrderSignature> = inputs
        .ledger
        .list_orders_for_account(inputs.account_id, inputs.mode, 32)?
        .into_iter()
        .filter(|o| {
            !matches!(o.state, OrderState::Draft | OrderState::Blocked)
                && o.created_utc >= recent_cutoff
        })
        .map(|o| RecentOrderSignature {
            internal_id: o.internal_id,
            request_id: o.request_id,
            exchange: o.exchange,
            tradingsymbol: o.tradingsymbol,
            side: o.side,
            quantity: o.quantity,
            submitted_utc: o.submitted_utc.unwrap_or(o.created_utc),
        })
        .collect();

    Ok(ActorSnapshotCache {
        bod_capital,
        is_halted,
        held_unknown_symbols: held,
        positions: inputs.positions.clone(),
        holdings: inputs.holdings.to_vec(),
        margins: inputs.margins.cloned(),
        working_orders,
        orders_today_count,
        recent_orders,
    })
}
