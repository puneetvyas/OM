//! Order lifecycle inside the Paper Engine: fills, expiry and IOC cancellation.

use super::accounting::settle_fill;
use super::matching::{
    apply_adverse_slippage, compute_market_protection_cap, walk_and_consume_book_depth,
};
use super::state::{PaperState, SymbolKey};
use super::{PaperExecutionEvent, PaperFillEvent};
use chrono::{DateTime, Utc};
use om_broker::{market_hours_status_ist, BrokerTradeSnapshot, MarketHoursStatus};
use om_domain::{BrokerOrderStatus, Money, OrderType, Price, Side, Validity};
use rust_decimal::Decimal;

pub(super) fn cancel_ioc_unfilled(
    st: &mut PaperState,
    idx: usize,
    reason: &str,
    now_utc: DateTime<Utc>,
) {
    st.remove_from_active_indexes(idx);
    st.orders[idx].status = BrokerOrderStatus::Cancelled;
    st.orders[idx].status_message = Some(reason.to_string());
    let (bid, ctag, fqty) = {
        let ord = &st.orders[idx];
        (
            ord.broker_order_id.clone(),
            ord.client_tag.clone(),
            ord.filled_quantity,
        )
    };
    st.event_queue.push_back(PaperExecutionEvent::Cancelled {
        broker_order_id: bid,
        client_tag: ctag,
        filled_quantity: fqty,
        reason: reason.to_string(),
        at_utc: now_utc,
    });
}

pub(super) fn expire_due_orders(st: &mut PaperState, now_utc: DateTime<Utc>) -> Vec<String> {
    let due_keys: Vec<DateTime<Utc>> = st
        .expiring_orders
        .range(..=now_utc)
        .map(|(k, _)| *k)
        .collect();
    if due_keys.is_empty() {
        return Vec::new();
    }

    let mut expired_ids = Vec::new();
    for key in due_keys {
        if let Some(indices) = st.expiring_orders.remove(&key) {
            for idx in indices {
                if st.orders[idx].is_terminal() {
                    continue;
                }
                let sym_key = SymbolKey {
                    exchange: st.orders[idx].exchange,
                    tradingsymbol: st.orders[idx].tradingsymbol.clone(),
                };
                if let Some(list) = st.active_orders_by_symbol.get_mut(&sym_key) {
                    list.retain(|&i| i != idx);
                    if list.is_empty() {
                        st.active_orders_by_symbol.remove(&sym_key);
                    }
                }
                let kind = match st.orders[idx].validity {
                    Validity::Day => "Day session close",
                    Validity::TtlMinutes(_) => "TTL",
                    Validity::Ioc => "IOC",
                };
                let reason = if st.orders[idx].filled_quantity > 0 {
                    format!("{kind} expired after partial fill")
                } else {
                    format!("{kind} expired unfilled")
                };
                st.orders[idx].status = BrokerOrderStatus::Cancelled;
                st.orders[idx].status_message = Some(reason.clone());
                let (bid, ctag, fqty) = {
                    let ord = &st.orders[idx];
                    (
                        ord.broker_order_id.clone(),
                        ord.client_tag.clone(),
                        ord.filled_quantity,
                    )
                };
                expired_ids.push(bid.clone());
                st.event_queue.push_back(PaperExecutionEvent::Expired {
                    broker_order_id: bid,
                    client_tag: ctag,
                    filled_quantity: fqty,
                    reason,
                    at_utc: now_utc,
                });
            }
        }
    }
    expired_ids
}

pub(super) fn try_match_order_against_book(
    st: &mut PaperState,
    idx: usize,
    sym_key: &SymbolKey,
    now_utc: DateTime<Utc>,
) -> Option<PaperFillEvent> {
    // Do NOT match orders when exchange market is closed (e.g., Saturday)!
    if matches!(
        market_hours_status_ist(st.orders[idx].exchange, now_utc, &st.calendar),
        MarketHoursStatus::Closed
    ) {
        if st.orders[idx].validity == Validity::Ioc {
            cancel_ioc_unfilled(st, idx, "IOC cancelled (market closed)", now_utc);
        }
        return None;
    }

    let (ltp_price, tick_token) = {
        let qb = st.quote_books.get(sym_key)?;
        (qb.last_price, qb.instrument_token)
    };
    let ltp = ltp_price.as_decimal();
    if ltp <= Decimal::ZERO {
        return None;
    }

    // Stop-loss trigger activation
    if !st.orders[idx].triggered {
        let trig = st.orders[idx].trigger_price?.as_decimal();
        let triggered = match st.orders[idx].side {
            Side::Buy => ltp >= trig,
            Side::Sell => ltp <= trig,
        };
        if !triggered {
            return None;
        }
        st.orders[idx].triggered = true;
        st.orders[idx].status = BrokerOrderStatus::Open;
    }

    let remaining = st.orders[idx].remaining();
    if remaining == 0 {
        return None;
    }

    let side = st.orders[idx].side;
    let order_type = st.orders[idx].order_type;
    let tick_size = st.orders[idx].tick_size;
    let price_scale = tick_size.scale().max(2);
    let is_market_like = matches!(order_type, OrderType::Market | OrderType::StopLossMarket);
    let max_qty = st
        .config
        .max_fill_qty_per_tick
        .map(|cap| remaining.min(cap))
        .unwrap_or(remaining);
    if max_qty == 0 {
        return None;
    }

    let price_cap: Option<Decimal> = if is_market_like {
        Some(compute_market_protection_cap(
            ltp,
            side,
            st.orders[idx].market_protection,
            st.config.auto_market_protection_pct,
            tick_size,
        ))
    } else {
        st.orders[idx].price.map(|p| p.as_decimal())
    };

    // P1-C: Mutate the single authoritative QuoteBook IN PLACE!
    let use_depth = st.config.use_market_depth;
    let slippage_bps = st.config.slippage_bps;
    let (fill_qty, fill_price_dec) = {
        let qb = st.quote_books.get_mut(sym_key)?;
        let depth_slice: &mut [om_broker::QuoteDepthLevel] = if use_depth {
            match side {
                Side::Buy => &mut qb.depth_sell,
                Side::Sell => &mut qb.depth_buy,
            }
        } else {
            &mut []
        };
        if !depth_slice.is_empty() {
            walk_and_consume_book_depth(depth_slice, side, max_qty, price_cap, price_scale)
        } else {
            let exec_price = if is_market_like {
                let slipped = apply_adverse_slippage(ltp, side, slippage_bps, tick_size);
                let within_cap = match (side, price_cap) {
                    (Side::Buy, Some(cap)) => slipped <= cap,
                    (Side::Sell, Some(floor)) => slipped >= floor,
                    _ => true,
                };
                if within_cap {
                    Some(slipped)
                } else {
                    None
                }
            } else {
                let limit_p = price_cap?;
                let crosses = match side {
                    Side::Buy => ltp <= limit_p,
                    Side::Sell => ltp >= limit_p,
                };
                if crosses {
                    let better = match side {
                        Side::Buy => ltp.min(limit_p),
                        Side::Sell => ltp.max(limit_p),
                    };
                    Some(better.round_dp(price_scale))
                } else {
                    None
                }
            };
            match exec_price {
                Some(p) if p > Decimal::ZERO => (max_qty, p),
                _ => (0, Decimal::ZERO),
            }
        }
    };

    if fill_qty == 0 {
        if st.orders[idx].validity == Validity::Ioc {
            let msg = if st.orders[idx].filled_quantity > 0 {
                "IOC remainder cancelled"
            } else {
                "IOC unfilled (price not marketable within band)"
            };
            cancel_ioc_unfilled(st, idx, msg, now_utc);
        }
        return None;
    }

    let fill_price = Price::new(fill_price_dec).ok()?;
    let mult = st.orders[idx].contract_multiplier;
    let turnover =
        Money::new((fill_price.as_decimal() * Decimal::from(fill_qty) * mult).round_dp(2));
    let charges = st.config.charges.compute(
        st.orders[idx].exchange,
        st.orders[idx].product,
        st.orders[idx].side,
        st.orders[idx].is_option,
        turnover,
        st.orders[idx].brokerage_charged_so_far,
    );

    st.orders[idx].brokerage_charged_so_far += charges.brokerage.as_decimal();
    st.orders[idx].filled_quantity += fill_qty;
    let became_terminal = if st.orders[idx].filled_quantity >= st.orders[idx].quantity {
        st.orders[idx].status = BrokerOrderStatus::Complete;
        true
    } else if st.orders[idx].validity == Validity::Ioc {
        st.orders[idx].status = BrokerOrderStatus::Cancelled;
        st.orders[idx].status_message = Some(format!(
            "IOC partially filled ({}/{}), remainder cancelled",
            st.orders[idx].filled_quantity, st.orders[idx].quantity
        ));
        true
    } else {
        st.orders[idx].status = BrokerOrderStatus::Open;
        false
    };
    if became_terminal {
        st.remove_from_active_indexes(idx);
    }

    let trade_seq = st.next_trade_seq;
    st.next_trade_seq += 1;
    let broker_trade_id = format!("PTRD{trade_seq:08}");

    let ord = &st.orders[idx];
    let trade_snap = BrokerTradeSnapshot {
        broker_order_id: ord.broker_order_id.clone(),
        broker_trade_id: broker_trade_id.clone(),
        exchange: ord.exchange,
        tradingsymbol: ord.tradingsymbol.clone(),
        side: ord.side,
        product: ord.product,
        quantity: fill_qty,
        average_price: fill_price,
        fill_timestamp_utc: now_utc,
    };
    let fill_event = PaperFillEvent {
        broker_order_id: ord.broker_order_id.clone(),
        broker_trade_id,
        client_tag: ord.client_tag.clone(),
        exchange: ord.exchange,
        tradingsymbol: ord.tradingsymbol.clone(),
        side: ord.side,
        product: ord.product,
        quantity: fill_qty,
        fill_price,
        charges: charges.clone(),
        filled_utc: now_utc,
        order_status_after: ord.status.clone(),
        cumulative_filled: ord.filled_quantity,
    };

    if st.orders[idx].instrument_token == 0 {
        st.orders[idx].instrument_token = tick_token;
    }
    st.trades.push(trade_snap);
    st.fill_events.push(fill_event.clone());
    st.event_queue
        .push_back(PaperExecutionEvent::Filled(Box::new(fill_event.clone())));

    settle_fill(
        st,
        idx,
        sym_key,
        fill_qty,
        fill_price,
        ltp_price,
        charges.total,
    );
    Some(fill_event)
}
