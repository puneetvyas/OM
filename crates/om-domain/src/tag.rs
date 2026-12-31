use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicU16, Ordering};
use thiserror::Error;
use uuid::Uuid;

/// Kite Connect restricts `tag` to max 20 alphanumeric characters (`^[A-Za-z0-9]{1,20}$`).
pub const KITE_TAG_LEN: usize = 20;
const OM_PREFIX: &str = "OM";
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Custom epoch: 2025-01-01T00:00:00Z (in ms). 42 bits covers ~139 years.
const OM_EPOCH_MS: i64 = 1_735_689_600_000;

static SEQ_COUNTER: AtomicU16 = AtomicU16::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderRole {
    /// Normal entry order (`OME...`).
    Entry,
    /// Exit or protective stop-loss order (`OMX...`) — preserved on Halt (STP-1).
    ExitOrStop,
    /// Emergency flatten close order (`OMF...`).
    Flatten,
    /// Multi-leg basket component (`OMB...`).
    Basket,
}

impl OrderRole {
    pub fn code(self) -> char {
        match self {
            Self::Entry => 'E',
            Self::ExitOrStop => 'X',
            Self::Flatten => 'F',
            Self::Basket => 'B',
        }
    }

    pub fn from_code(c: char) -> Option<Self> {
        match c {
            'E' => Some(Self::Entry),
            'X' => Some(Self::ExitOrStop),
            'F' => Some(Self::Flatten),
            'B' => Some(Self::Basket),
            _ => None,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TagError {
    #[error("client_tag must be 1..=20 alphanumeric characters, got length {0}")]
    InvalidLength(usize),
    #[error("client_tag contains non-alphanumeric character")]
    InvalidCharacters,
}

/// Broker correlation tag conforming strictly to Kite Connect's 20-char alphanumeric rule (ADR-10).
///
/// Format: `OM` (2) + `<role: E|X|F|B>` (1) + `<17-char custom 85-bit Crockford Base32>` (17) = 20 chars
/// (42-bit ms since 2025-01-01 UTC + 16-bit atomic sequence + 27-bit UUIDv4 randomness).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientTag(String);

impl ClientTag {
    /// Generates a new time-ordered, collision-free 20-character alphanumeric tag.
    ///
    /// Bit layout (85 bits -> 17 Crockford Base32 chars):
    /// - 42 bits: milliseconds since 2025-01-01 UTC (~139 years)
    /// - 16 bits: atomic monotonic sequence (65,536 guaranteed unique tags/ms per process)
    /// - 27 bits: cryptographic randomness from UUIDv4 (cross-restart collision safety)
    pub fn generate(role: OrderRole) -> Self {
        let now_ms = (Utc::now().timestamp_millis() - OM_EPOCH_MS).max(0) as u64;
        let ts_42 = u128::from(now_ms & ((1u64 << 42) - 1));
        let seq_16 = u128::from(SEQ_COUNTER.fetch_add(1, Ordering::Relaxed));

        let rand_bytes = *Uuid::new_v4().as_bytes();
        let rand_raw =
            u32::from_be_bytes([rand_bytes[0], rand_bytes[1], rand_bytes[2], rand_bytes[3]]);
        let rand_27 = u128::from(rand_raw & ((1u32 << 27) - 1));

        let mut bit_buf: u128 = (ts_42 << 43) | (seq_16 << 27) | rand_27;

        let mut out = String::with_capacity(KITE_TAG_LEN);
        out.push_str(OM_PREFIX);
        out.push(role.code());

        let mut chars = ['0'; 17];
        for i in (0..17).rev() {
            let idx = (bit_buf & 0x1F) as usize;
            chars[i] = CROCKFORD[idx] as char;
            bit_buf >>= 5;
        }
        for c in chars {
            out.push(c);
        }
        Self(out)
    }

    /// Parses and validates an existing broker tag.
    pub fn parse(raw: impl Into<String>) -> Result<Self, TagError> {
        let s = raw.into();
        if s.is_empty() || s.len() > KITE_TAG_LEN {
            return Err(TagError::InvalidLength(s.len()));
        }
        if !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(TagError::InvalidCharacters);
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns true if this tag follows OM's `OM<role><17-id>` namespace.
    pub fn is_om_originated(&self) -> bool {
        self.0.len() == KITE_TAG_LEN && self.0.starts_with(OM_PREFIX) && self.role().is_some()
    }

    /// Extracts the encoded order role if this is an OM-originated tag.
    pub fn role(&self) -> Option<OrderRole> {
        if !self.0.starts_with(OM_PREFIX) {
            return None;
        }
        self.0.chars().nth(2).and_then(OrderRole::from_code)
    }
}

impl fmt::Display for ClientTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn generates_valid_unique_20_char_alphanumeric_tags() {
        let mut seen = HashSet::new();
        for role in [
            OrderRole::Entry,
            OrderRole::ExitOrStop,
            OrderRole::Flatten,
            OrderRole::Basket,
        ] {
            for _ in 0..50 {
                let tag = ClientTag::generate(role);
                assert_eq!(tag.as_str().len(), 20);
                assert!(tag.as_str().bytes().all(|b| b.is_ascii_alphanumeric()));
                assert!(tag.is_om_originated());
                assert_eq!(tag.role(), Some(role));
                assert!(seen.insert(tag.as_str().to_string()));
            }
        }
    }

    #[test]
    fn rejects_invalid_tags() {
        assert_eq!(ClientTag::parse(""), Err(TagError::InvalidLength(0)));
        assert_eq!(
            ClientTag::parse("OM-12345"),
            Err(TagError::InvalidCharacters)
        );
        assert_eq!(
            ClientTag::parse("ABCDEFGHIJKLMNOPQRSTU"),
            Err(TagError::InvalidLength(21))
        );
    }
}
