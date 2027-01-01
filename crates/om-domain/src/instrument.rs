use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Exchange {
    NSE,
    BSE,
    NFO,
    BFO,
    CDS,
    MCX,
}

impl Exchange {
    /// Reads an exchange code such as `NSE`, ignoring case and surrounding spaces.
    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "NSE" => Some(Self::NSE),
            "BSE" => Some(Self::BSE),
            "NFO" => Some(Self::NFO),
            "BFO" => Some(Self::BFO),
            "CDS" => Some(Self::CDS),
            "MCX" => Some(Self::MCX),
            _ => None,
        }
    }
}

impl fmt::Display for Exchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Product {
    /// Cash & Carry (equity delivery).
    CNC,
    /// Margin Intraday Square-off.
    MIS,
    /// Normal carry-forward (F&O / CDS / MCX).
    NRML,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderType {
    Market,
    Limit,
    StopLossLimit,
    StopLossMarket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Validity {
    Day,
    Ioc,
    TtlMinutes(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

/// Broker-agnostic instrument definition refreshed daily (MKT-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instrument {
    pub instrument_token: u64,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub name: Option<String>,
    /// Zerodha instrument type (`"EQ"`, `"FUT"`, `"CE"`, `"PE"`, etc.) for exact search filtering (MKT-2).
    #[serde(default)]
    pub instrument_type: String,
    /// Zerodha segment (`"NSE"`, `"NFO-OPT"`, `"INDICES"`, etc.); `"INDICES"` rows may have 0 tick/lot size.
    #[serde(default)]
    pub segment: String,
    pub expiry: Option<NaiveDate>,
    #[serde(with = "rust_decimal::serde::str_option")]
    pub strike: Option<Decimal>,
    pub lot_size: u32,
    #[serde(with = "rust_decimal::serde::str")]
    pub tick_size: Decimal,
    pub valid_date: NaiveDate,
}

impl Instrument {
    pub fn is_index(&self) -> bool {
        self.segment.eq_ignore_ascii_case("INDICES")
    }
}

/// Changes flagged during daily instrument master refresh (MKT-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentDiff {
    pub instrument_token: u64,
    pub tradingsymbol: String,
    pub lot_size_changed: Option<(u32, u32)>,
    pub tick_size_changed: Option<(Decimal, Decimal)>,
    pub expiry_changed: Option<(Option<NaiveDate>, Option<NaiveDate>)>,
}

impl Instrument {
    pub fn diff(&self, newer: &Self) -> Option<InstrumentDiff> {
        let lot_size_changed =
            (self.lot_size != newer.lot_size).then_some((self.lot_size, newer.lot_size));
        let tick_size_changed =
            (self.tick_size != newer.tick_size).then_some((self.tick_size, newer.tick_size));
        let expiry_changed = (self.expiry != newer.expiry).then_some((self.expiry, newer.expiry));

        if lot_size_changed.is_none() && tick_size_changed.is_none() && expiry_changed.is_none() {
            return None;
        }
        Some(InstrumentDiff {
            instrument_token: newer.instrument_token,
            tradingsymbol: newer.tradingsymbol.clone(),
            lot_size_changed,
            tick_size_changed,
            expiry_changed,
        })
    }
}
