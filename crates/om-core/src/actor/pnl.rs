//! Profit and loss for the daily loss limit (`RSK-4`).

use crate::market_data::MarketHub;
use om_broker::PositionEntry;
use om_domain::{Money, Product};
use om_risk::HaltReason;
use rust_decimal::Decimal;
use std::time::Instant;

/// Account P&L as both the Risk Gate and the background loss check see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AccountPnl {
    pub(super) realised: Money,
    pub(super) unrealised: Money,
}

impl AccountPnl {
    /// Values open positions at live prices, or uses the broker's own figure where there is none.
    pub(super) fn measure(positions: &[PositionEntry], hub: &MarketHub) -> Self {
        let master = hub.instruments();
        let mut realised = Decimal::ZERO;
        let mut unrealised = Decimal::ZERO;
        for p in positions {
            realised += p.realised_pnl.as_decimal();
            // A negative delivery row is stock sold out of holdings, not a short position. It no
            // longer gains or loses with the price.
            if p.quantity == 0 || (p.quantity < 0 && p.product == Product::CNC) {
                continue;
            }
            let multiplier = master
                .meta(p.exchange, &p.tradingsymbol)
                .map(|m| m.contract_multiplier);
            let live_price = hub
                .risk_market_snapshot(
                    p.exchange,
                    &p.tradingsymbol,
                    chrono::Utc::now(),
                    Instant::now(),
                )
                .last_price;
            unrealised += match (live_price, multiplier) {
                (Some(price), Some(multiplier)) => {
                    (price.as_decimal() - p.average_price.as_decimal())
                        * Decimal::from(p.quantity)
                        * multiplier
                }
                _ => p.unrealised_pnl.as_decimal(),
            };
        }
        Self {
            realised: Money::new(realised),
            unrealised: Money::new(unrealised),
        }
    }

    /// Halt reason quoting today's loss against the limit.
    pub(super) fn loss_halt_reason(&self, limit: Money) -> HaltReason {
        HaltReason::DailyLossLimitBreached {
            daily_loss: self.loss(),
            limit,
        }
    }

    pub(super) fn breaches(&self, limit: Money) -> bool {
        limit.as_decimal() > Decimal::ZERO && self.loss().as_decimal() >= limit.as_decimal()
    }

    fn loss(&self) -> Money {
        let total = self.realised.as_decimal() + self.unrealised.as_decimal();
        Money::new((-total).max(Decimal::ZERO))
    }
}

/// Largest loss allowed today.
pub(super) fn loss_limit(bod_capital: Money, max_loss_pct: Decimal) -> Money {
    Money::new(bod_capital.as_decimal() * max_loss_pct / Decimal::from(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_broker::MarketCalendar;
    use om_domain::{Exchange, Price};

    fn row(product: Product, quantity: i64, unrealised: i64) -> PositionEntry {
        PositionEntry {
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            instrument_token: 1,
            product,
            quantity,
            overnight_quantity: 0,
            average_price: Price::from_str_exact("1500").unwrap(),
            last_price: Price::from_str_exact("1500").unwrap(),
            realised_pnl: Money::new((-100).into()),
            unrealised_pnl: Money::new(unrealised.into()),
            total_pnl: Money::ZERO,
        }
    }

    #[test]
    fn stock_sold_from_holdings_is_not_valued_as_a_short_position() {
        let hub = MarketHub::new(5, MarketCalendar::default(), None);
        let rows = [
            row(Product::MIS, 10, -2_900),
            row(Product::CNC, -10, -50_000),
        ];
        let pnl = AccountPnl::measure(&rows, &hub);
        assert_eq!(pnl.unrealised, Money::new((-2_900).into()));
        assert!(pnl.breaches(Money::new(3_100.into())));
        assert!(!pnl.breaches(Money::new(3_101.into())));
        assert_eq!(
            pnl.loss_halt_reason(Money::new(3_000.into())),
            HaltReason::DailyLossLimitBreached {
                daily_loss: Money::new(3_100.into()),
                limit: Money::new(3_000.into()),
            }
        );
    }
}
