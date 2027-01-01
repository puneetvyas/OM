//! Effective-dated Indian statutory & Zerodha charge schedule (`config/charges.toml`, `REP-3`, `STR-1`).

use om_domain::{Exchange, Money, Product, Side};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Exact component breakdown of Indian equity/derivative transaction charges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndianChargeBreakdown {
    /// Effective-dated schedule version applied (e.g. `"IN-ZERODHA-2026-04-01"`).
    pub schedule_version: String,
    pub brokerage: Money,
    pub stt_ctt: Money,
    pub exchange_txn: Money,
    pub sebi_fee: Money,
    pub stamp_duty: Money,
    pub gst: Money,
    pub total: Money,
}

impl Default for IndianChargeBreakdown {
    fn default() -> Self {
        Self {
            schedule_version: String::new(),
            brokerage: Money::ZERO,
            stt_ctt: Money::ZERO,
            exchange_txn: Money::ZERO,
            sebi_fee: Money::ZERO,
            stamp_duty: Money::ZERO,
            gst: Money::ZERO,
            total: Money::ZERO,
        }
    }
}

/// Versioned, effective-dated Indian statutory & Zerodha charge schedule loaded from `config/charges.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndianChargeSchedule {
    pub version: String,
    pub effective_from: String,
    #[serde(default)]
    pub source_note: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub flat_brokerage_inr: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub intraday_brokerage_rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub gst_rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub sebi_rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stt_equity_delivery_both: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stt_equity_intraday_sell: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stt_equity_futures_sell: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stt_equity_options_sell: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub ctt_mcx_futures_sell: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub ctt_mcx_options_sell: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_nse_equity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_bse_equity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_nfo_futures: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_nfo_options: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_mcx: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exch_cds: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_equity_delivery_buy: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_equity_intraday_buy: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_futures_buy: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_options_buy: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_mcx_buy: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub stamp_cds_buy: Decimal,
}

impl Default for IndianChargeSchedule {
    fn default() -> Self {
        Self::from_toml_str(include_str!("../../../../config/charges.toml"))
            .expect("bundled config/charges.toml must be valid")
    }
}

impl IndianChargeSchedule {
    pub fn from_toml_str(src: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(src)
    }

    pub fn compute(
        &self,
        exchange: Exchange,
        product: Product,
        side: Side,
        is_option: bool,
        turnover: Money,
        brokerage_charged_so_far: Decimal,
    ) -> IndianChargeBreakdown {
        let tv = turnover.as_decimal().abs();
        if tv.is_zero() {
            return IndianChargeBreakdown {
                schedule_version: self.version.clone(),
                ..Default::default()
            };
        }
        let is_equity = matches!(exchange, Exchange::NSE | Exchange::BSE);
        let remaining_cap = (self.flat_brokerage_inr - brokerage_charged_so_far).max(Decimal::ZERO);

        let brokerage = if (is_equity && product == Product::CNC) || remaining_cap.is_zero() {
            Decimal::ZERO
        } else if is_option {
            remaining_cap
        } else {
            (tv * self.intraday_brokerage_rate).min(remaining_cap)
        }
        .round_dp(2);

        let stt_rate = match (exchange, product, is_option, side) {
            (Exchange::NSE | Exchange::BSE, Product::CNC, _, _) => self.stt_equity_delivery_both,
            (Exchange::NSE | Exchange::BSE, Product::MIS, _, Side::Sell) => {
                self.stt_equity_intraday_sell
            }
            (Exchange::NFO | Exchange::BFO, _, false, Side::Sell) => self.stt_equity_futures_sell,
            (Exchange::NFO | Exchange::BFO, _, true, Side::Sell) => self.stt_equity_options_sell,
            (Exchange::MCX, _, false, Side::Sell) => self.ctt_mcx_futures_sell,
            (Exchange::MCX, _, true, Side::Sell) => self.ctt_mcx_options_sell,
            _ => Decimal::ZERO,
        };
        let stt_ctt = (tv * stt_rate).round_dp(2);

        let exch_rate = match (exchange, is_option) {
            (Exchange::NSE, _) => self.exch_nse_equity,
            (Exchange::BSE, _) => self.exch_bse_equity,
            (Exchange::NFO | Exchange::BFO, false) => self.exch_nfo_futures,
            (Exchange::NFO | Exchange::BFO, true) => self.exch_nfo_options,
            (Exchange::MCX, _) => self.exch_mcx,
            (Exchange::CDS, _) => self.exch_cds,
        };
        let exchange_txn = (tv * exch_rate).round_dp(2);
        let sebi_fee = (tv * self.sebi_rate).round_dp(2);

        let stamp_rate = if side == Side::Buy {
            match (exchange, product, is_option) {
                (Exchange::NSE | Exchange::BSE, Product::CNC, _) => self.stamp_equity_delivery_buy,
                (Exchange::NSE | Exchange::BSE, Product::MIS, _) => self.stamp_equity_intraday_buy,
                (Exchange::NFO | Exchange::BFO, _, false) => self.stamp_futures_buy,
                (Exchange::NFO | Exchange::BFO, _, true) => self.stamp_options_buy,
                (Exchange::MCX, _, _) => self.stamp_mcx_buy,
                (Exchange::CDS, _, _) => self.stamp_cds_buy,
                _ => Decimal::ZERO,
            }
        } else {
            Decimal::ZERO
        };
        let stamp_duty = (tv * stamp_rate).round_dp(2);

        let gst = ((brokerage + exchange_txn + sebi_fee) * self.gst_rate).round_dp(2);
        let total = (brokerage + stt_ctt + exchange_txn + sebi_fee + stamp_duty + gst).round_dp(2);

        IndianChargeBreakdown {
            schedule_version: self.version.clone(),
            brokerage: Money::new(brokerage),
            stt_ctt: Money::new(stt_ctt),
            exchange_txn: Money::new(exchange_txn),
            sebi_fee: Money::new(sebi_fee),
            stamp_duty: Money::new(stamp_duty),
            gst: Money::new(gst),
            total: Money::new(total),
        }
    }
}
