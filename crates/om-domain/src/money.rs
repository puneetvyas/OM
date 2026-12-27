use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Add, Sub};

/// Fixed-precision monetary amount in INR (never IEEE-754 floating point).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Money(#[serde(with = "rust_decimal::serde::str")] Decimal);

impl Money {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub fn new(value: Decimal) -> Self {
        Self(value)
    }

    pub fn from_str_exact(s: &str) -> Result<Self, rust_decimal::Error> {
        Ok(Self(s.parse::<Decimal>()?))
    }

    pub fn as_decimal(&self) -> Decimal {
        self.0
    }

    pub fn abs(&self) -> Self {
        Self(self.0.abs())
    }

    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    pub fn is_negative(&self) -> bool {
        self.0.is_sign_negative() && !self.0.is_zero()
    }

    pub fn max(self, other: Self) -> Self {
        if self.0 >= other.0 {
            self
        } else {
            other
        }
    }
}

impl Add for Money {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl Sub for Money {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0 - rhs.0)
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Fixed-precision instrument price with tick-size validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Price(#[serde(with = "rust_decimal::serde::str")] Decimal);

impl Price {
    pub fn new(value: Decimal) -> Result<Self, &'static str> {
        if value.is_sign_negative() {
            return Err("price cannot be negative");
        }
        Ok(Self(value))
    }

    pub fn from_str_exact(s: &str) -> Result<Self, String> {
        let dec = s.parse::<Decimal>().map_err(|e| e.to_string())?;
        Self::new(dec).map_err(|e| e.to_string())
    }

    pub fn as_decimal(&self) -> Decimal {
        self.0
    }

    /// Checks whether this price is an exact multiple of the instrument tick size.
    pub fn is_aligned_to_tick(&self, tick_size: Decimal) -> bool {
        if tick_size <= Decimal::ZERO {
            return false;
        }
        (self.0 % tick_size).is_zero()
    }

    /// Computes notional value (`price * qty`) in exact decimal arithmetic.
    pub fn notional(&self, qty: u64) -> Money {
        Money(self.0 * Decimal::from(qty))
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_notional_and_tick_alignment() {
        let p = Price::from_str_exact("1500.05").unwrap();
        let tick = "0.05".parse::<Decimal>().unwrap();
        assert!(p.is_aligned_to_tick(tick));
        assert_eq!(p.notional(10), Money::from_str_exact("15000.50").unwrap());

        let bad = Price::from_str_exact("1500.03").unwrap();
        assert!(!bad.is_aligned_to_tick(tick));
    }
}
