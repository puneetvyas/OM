//! Cash, positions, holdings, charges and margin for the Paper Engine.

use super::state::{PaperPosition, PaperState, PositionKey, SymbolKey};
use super::PaperEngineConfig;
use chrono::{DateTime, Utc};
use om_broker::{MarginsSnapshot, SegmentMargin};
use om_domain::{Exchange, Money, Price, Product, Side};
use rust_decimal::Decimal;
use std::collections::HashMap;

/// Books one fill: consumes CNC holdings, updates the position, and moves cash and charges once.
pub(super) fn settle_fill(
    st: &mut PaperState,
    idx: usize,
    sym_key: &SymbolKey,
    fill_qty: u64,
    fill_price: Price,
    ltp_price: Price,
    charges_total: Money,
) {
    let ord = &st.orders[idx];
    let ord_exchange = ord.exchange;
    let ord_symbol = ord.tradingsymbol.clone();
    let ord_token = ord.instrument_token;
    let ord_product = ord.product;
    let ord_side = ord.side;
    let ord_is_opt = ord.is_option;
    let mult = ord.contract_multiplier;
    let price_scale = ord.tick_size.scale().max(2);

    st.total_charges = st.total_charges + charges_total;

    // Accumulate exact cash delta across holdings + position, and deduct `charges_total` ONCE!
    let mut cash_delta = Decimal::ZERO;
    let mut fill_qty_for_pos = fill_qty;

    if ord_product == Product::CNC && ord_side == Side::Sell {
        let current_pos = st
            .positions
            .get(&PositionKey {
                exchange: ord_exchange,
                tradingsymbol: ord_symbol.clone(),
                product: Product::CNC,
            })
            .map(|p| p.quantity.max(0) as u64)
            .unwrap_or(0);
        if fill_qty > current_pos {
            let mut from_holdings = fill_qty - current_pos;
            let mut realised_from_holding = Decimal::ZERO;
            for h in &mut st.holdings {
                if from_holdings == 0 {
                    break;
                }
                if h.exchange == ord_exchange && h.tradingsymbol.eq_ignore_ascii_case(&ord_symbol) {
                    let take_settled = from_holdings.min(h.quantity);
                    h.quantity -= take_settled;
                    from_holdings -= take_settled;
                    let take_t1 = from_holdings.min(h.t1_quantity);
                    h.t1_quantity -= take_t1;
                    from_holdings -= take_t1;
                    let taken = take_settled + take_t1;
                    if taken > 0 {
                        let cost = h.average_price.as_decimal();
                        realised_from_holding +=
                            (fill_price.as_decimal() - cost) * Decimal::from(taken) * mult;
                    }
                }
            }
            let used_from_holding = (fill_qty - current_pos) - from_holdings;
            fill_qty_for_pos = fill_qty - used_from_holding;
            if used_from_holding > 0 {
                cash_delta += fill_price.as_decimal() * Decimal::from(used_from_holding) * mult;
                let pkey = PositionKey {
                    exchange: ord_exchange,
                    tradingsymbol: ord_symbol.clone(),
                    product: Product::CNC,
                };
                let is_new = !st.positions.contains_key(&pkey);
                let pos = st
                    .positions
                    .entry(pkey.clone())
                    .or_insert_with(|| PaperPosition {
                        exchange: ord_exchange,
                        tradingsymbol: ord_symbol.clone(),
                        instrument_token: ord_token,
                        product: Product::CNC,
                        is_option: ord_is_opt,
                        contract_multiplier: mult,
                        quantity: 0,
                        average_price: Price::new(Decimal::ZERO).unwrap(),
                        last_price: ltp_price,
                        realised_pnl: Money::ZERO,
                        sold_from_holdings: 0,
                    });
                if is_new {
                    st.positions_by_symbol
                        .entry(sym_key.clone())
                        .or_default()
                        .push(pkey);
                }
                pos.realised_pnl =
                    Money::new((pos.realised_pnl.as_decimal() + realised_from_holding).round_dp(2));
                pos.sold_from_holdings += used_from_holding;
            }
        }
    }

    if fill_qty_for_pos > 0 {
        let realised_delta = apply_fill_to_position(
            &mut st.positions,
            &mut st.positions_by_symbol,
            ord_exchange,
            &ord_symbol,
            ord_token,
            ord_product,
            ord_is_opt,
            ord_side,
            fill_qty_for_pos,
            fill_price,
            ltp_price,
            mult,
            price_scale,
        );
        cash_delta += realised_delta.as_decimal();
    }

    // Deduct charges EXACTLY ONCE per fill (never doubled on position + holdings split!).
    let net_cash_delta = (cash_delta - charges_total.as_decimal()).round_dp(2);
    if ord_exchange == Exchange::MCX {
        if let Some(cash) = &mut st.commodity_cash {
            *cash = Money::new((cash.as_decimal() + net_cash_delta).round_dp(2));
        }
    } else {
        st.equity_cash = Money::new((st.equity_cash.as_decimal() + net_cash_delta).round_dp(2));
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_fill_to_position(
    positions: &mut HashMap<PositionKey, PaperPosition>,
    positions_by_symbol: &mut HashMap<SymbolKey, Vec<PositionKey>>,
    exchange: Exchange,
    tradingsymbol: &str,
    instrument_token: u64,
    product: Product,
    is_option: bool,
    side: Side,
    fill_qty: u64,
    fill_price: Price,
    last_price: Price,
    contract_multiplier: Decimal,
    price_scale: u32,
) -> Money {
    let key = PositionKey {
        exchange,
        tradingsymbol: tradingsymbol.to_string(),
        product,
    };
    let signed_fill: i64 = match side {
        Side::Buy => fill_qty as i64,
        Side::Sell => -(fill_qty as i64),
    };

    let is_new = !positions.contains_key(&key);
    let pos = positions
        .entry(key.clone())
        .or_insert_with(|| PaperPosition {
            exchange,
            tradingsymbol: tradingsymbol.to_string(),
            instrument_token,
            product,
            is_option,
            contract_multiplier,
            quantity: 0,
            average_price: fill_price,
            last_price,
            realised_pnl: Money::ZERO,
            sold_from_holdings: 0,
        });
    if is_new {
        let skey = SymbolKey {
            exchange,
            tradingsymbol: tradingsymbol.to_string(),
        };
        positions_by_symbol.entry(skey).or_default().push(key);
    }

    pos.last_price = last_price;
    pos.contract_multiplier = contract_multiplier;
    pos.is_option = is_option;
    if pos.instrument_token == 0 {
        pos.instrument_token = instrument_token;
    }

    let old_qty = pos.quantity;
    let new_qty = old_qty + signed_fill;
    let mut realised_delta = Decimal::ZERO;

    if old_qty == 0 || (old_qty > 0 && signed_fill > 0) || (old_qty < 0 && signed_fill < 0) {
        let total_abs = old_qty.unsigned_abs() + fill_qty;
        let weighted = pos.average_price.as_decimal() * Decimal::from(old_qty.unsigned_abs())
            + fill_price.as_decimal() * Decimal::from(fill_qty);
        let avg = (weighted / Decimal::from(total_abs)).round_dp(price_scale);
        pos.average_price = Price::new(avg).unwrap_or(fill_price);
        pos.quantity = new_qty;
    } else {
        let closed_qty = old_qty.unsigned_abs().min(fill_qty);
        let pnl_per_unit = if old_qty > 0 {
            fill_price.as_decimal() - pos.average_price.as_decimal()
        } else {
            pos.average_price.as_decimal() - fill_price.as_decimal()
        };
        realised_delta =
            (pnl_per_unit * Decimal::from(closed_qty) * contract_multiplier).round_dp(2);
        pos.realised_pnl = Money::new((pos.realised_pnl.as_decimal() + realised_delta).round_dp(2));
        pos.quantity = new_qty;

        if new_qty == 0 {
            pos.average_price = Price::new(Decimal::ZERO).expect("zero price");
        } else if (old_qty > 0 && new_qty < 0) || (old_qty < 0 && new_qty > 0) {
            pos.average_price = fill_price;
        }
    }

    Money::new(realised_delta)
}

pub(super) fn available_sellable_cnc_qty(
    st: &PaperState,
    sym_key: &SymbolKey,
    exclude_order_idx: Option<usize>,
) -> u64 {
    let pos_long = st
        .positions
        .get(&PositionKey {
            exchange: sym_key.exchange,
            tradingsymbol: sym_key.tradingsymbol.clone(),
            product: Product::CNC,
        })
        .map(|p| p.quantity.max(0) as u64)
        .unwrap_or(0);
    let holding_qty: u64 = st
        .holdings
        .iter()
        .filter(|h| {
            h.exchange == sym_key.exchange
                && h.tradingsymbol.eq_ignore_ascii_case(&sym_key.tradingsymbol)
        })
        .fold(0u64, |acc, h| {
            acc.saturating_add(h.quantity).saturating_add(h.t1_quantity)
        });
    let already_working_sells: u64 = st
        .active_orders_by_symbol
        .get(sym_key)
        .map(|indices| {
            indices
                .iter()
                .filter(|&&i| Some(i) != exclude_order_idx)
                .map(|&i| &st.orders[i])
                .filter(|o| o.product == Product::CNC && o.side == Side::Sell && !o.is_terminal())
                .fold(0u64, |acc, o| acc.saturating_add(o.remaining()))
        })
        .unwrap_or(0);
    pos_long
        .saturating_add(holding_qty)
        .saturating_sub(already_working_sells)
}

pub(super) fn is_order_reducing_inventory(
    st: &PaperState,
    sym_key: &SymbolKey,
    product: Product,
    side: Side,
    qty: u64,
    exclude_order_idx: Option<usize>,
) -> bool {
    let pos_qty = st
        .positions
        .get(&PositionKey {
            exchange: sym_key.exchange,
            tradingsymbol: sym_key.tradingsymbol.clone(),
            product,
        })
        .map(|p| p.quantity)
        .unwrap_or(0);
    let holding_long = if product == Product::CNC {
        st.holdings
            .iter()
            .filter(|h| {
                h.exchange == sym_key.exchange
                    && h.tradingsymbol.eq_ignore_ascii_case(&sym_key.tradingsymbol)
            })
            .fold(0i64, |acc, h| {
                acc.saturating_add(h.quantity.saturating_add(h.t1_quantity) as i64)
            })
    } else {
        0
    };
    let effective_net = pos_qty.saturating_add(holding_long);
    let other_same_side: u64 = st
        .active_orders_by_symbol
        .get(sym_key)
        .map(|indices| {
            indices
                .iter()
                .filter(|&&i| Some(i) != exclude_order_idx)
                .map(|&i| &st.orders[i])
                .filter(|o| o.product == product && o.side == side && !o.is_terminal())
                .fold(0u64, |acc, o| acc.saturating_add(o.remaining()))
        })
        .unwrap_or(0);
    let combined = qty.saturating_add(other_same_side);
    match side {
        Side::Sell => effective_net > 0 && combined <= effective_net as u64,
        Side::Buy => effective_net < 0 && combined <= effective_net.unsigned_abs(),
    }
}

/// Computes required margin: option buyers ALWAYS pay 100% of premium (no leverage on option buying!).
pub(super) fn required_margin_for_qty(
    cfg: &PaperEngineConfig,
    product: Product,
    side: Side,
    is_option: bool,
    price: Decimal,
    qty: u64,
    contract_multiplier: Decimal,
) -> Decimal {
    let notional = price * Decimal::from(qty) * contract_multiplier;
    let frac = if is_option && side == Side::Buy {
        Decimal::ONE
    } else {
        match product {
            Product::CNC => Decimal::ONE,
            Product::MIS => cfg.mis_margin_fraction,
            Product::NRML => cfg.nrml_margin_fraction,
        }
    };
    (notional * frac).round_dp(2)
}

pub(super) fn build_margins_snapshot(st: &PaperState, now_utc: DateTime<Utc>) -> MarginsSnapshot {
    let (eq_used, com_used) = compute_used_margins(st);
    let eq_avail = Money::new(
        (st.equity_cash.as_decimal() - eq_used.as_decimal())
            .max(Decimal::ZERO)
            .round_dp(2),
    );
    let commodity = st.commodity_cash.map(|cash| {
        let avail = Money::new(
            (cash.as_decimal() - com_used.as_decimal())
                .max(Decimal::ZERO)
                .round_dp(2),
        );
        SegmentMargin {
            enabled: true,
            available_cash: cash,
            collateral: Money::ZERO,
            used_margin: com_used,
            net_available: avail,
        }
    });
    MarginsSnapshot {
        equity: SegmentMargin {
            enabled: true,
            available_cash: st.equity_cash,
            collateral: Money::ZERO,
            used_margin: eq_used,
            net_available: eq_avail,
        },
        commodity,
        fetched_utc: now_utc,
    }
}

fn compute_used_margins(st: &PaperState) -> (Money, Money) {
    let mut eq_used = Decimal::ZERO;
    let mut com_used = Decimal::ZERO;

    for pos in st.positions.values() {
        if pos.quantity == 0 {
            continue;
        }
        let side = if pos.quantity > 0 {
            Side::Buy
        } else {
            Side::Sell
        };
        let req_margin = required_margin_for_qty(
            &st.config,
            pos.product,
            side,
            pos.is_option,
            pos.average_price.as_decimal(),
            pos.quantity.unsigned_abs(),
            pos.contract_multiplier,
        );
        if pos.exchange == Exchange::MCX {
            com_used += req_margin;
        } else {
            eq_used += req_margin;
        }
    }

    for (sym_key, indices) in &st.active_orders_by_symbol {
        for &idx in indices {
            let order = &st.orders[idx];
            if order.is_terminal() || order.remaining() == 0 {
                continue;
            }
            if is_order_reducing_inventory(
                st,
                sym_key,
                order.product,
                order.side,
                order.remaining(),
                Some(idx),
            ) {
                continue;
            }
            let ref_p = order
                .price
                .or(order.trigger_price)
                .or_else(|| st.quote_books.get(sym_key).map(|q| q.last_price))
                .map(|p| p.as_decimal())
                .unwrap_or(Decimal::ZERO);
            if ref_p <= Decimal::ZERO {
                continue;
            }
            let req_margin = required_margin_for_qty(
                &st.config,
                order.product,
                order.side,
                order.is_option,
                ref_p,
                order.remaining(),
                order.contract_multiplier,
            );
            if order.exchange == Exchange::MCX {
                com_used += req_margin;
            } else {
                eq_used += req_margin;
            }
        }
    }

    (
        Money::new(eq_used.round_dp(2)),
        Money::new(com_used.round_dp(2)),
    )
}
