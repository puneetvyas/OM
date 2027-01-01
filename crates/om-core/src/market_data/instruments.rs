//! The daily instrument master, built once and then only read.

use super::contracts::default_contract_multiplier;
use chrono::NaiveDate;
use om_broker::{search_instruments, InstrumentMasterDiff, InstrumentSearchQuery};
use om_domain::{Exchange, Instrument};
use om_risk::InstrumentMeta;
use std::collections::HashMap;

/// All instruments for one trading day, indexed by token and by symbol.
///
/// Readers share it through an `Arc`, so searching 100,000 rows never holds up a tick.
#[derive(Debug, Default)]
pub struct InstrumentMaster {
    instruments: Vec<Instrument>,
    by_token: HashMap<u64, usize>,
    by_symbol: HashMap<(Exchange, String), usize>,
    valid_date: Option<NaiveDate>,
    last_diff: Option<InstrumentMasterDiff>,
    conflicting_duplicates: Vec<u64>,
}

impl InstrumentMaster {
    pub fn new(instruments: Vec<Instrument>, valid_date: Option<NaiveDate>) -> Self {
        Self::with_refresh_report(instruments, valid_date, None, Vec::new())
    }

    pub fn with_refresh_report(
        instruments: Vec<Instrument>,
        valid_date: Option<NaiveDate>,
        last_diff: Option<InstrumentMasterDiff>,
        conflicting_duplicates: Vec<u64>,
    ) -> Self {
        let mut by_token = HashMap::with_capacity(instruments.len());
        let mut by_symbol = HashMap::with_capacity(instruments.len());
        for (index, inst) in instruments.iter().enumerate() {
            by_token.insert(inst.instrument_token, index);
            by_symbol.insert(
                (inst.exchange, inst.tradingsymbol.to_ascii_uppercase()),
                index,
            );
        }
        Self {
            instruments,
            by_token,
            by_symbol,
            valid_date,
            last_diff,
            conflicting_duplicates,
        }
    }

    pub fn valid_date(&self) -> Option<NaiveDate> {
        self.valid_date
    }

    pub fn last_diff(&self) -> Option<&InstrumentMasterDiff> {
        self.last_diff.as_ref()
    }

    pub fn conflicting_duplicates(&self) -> &[u64] {
        &self.conflicting_duplicates
    }

    pub fn len(&self) -> usize {
        self.instruments.len()
    }

    pub fn is_empty(&self) -> bool {
        self.instruments.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Instrument> {
        self.instruments.iter()
    }

    pub fn by_token(&self, token: u64) -> Option<&Instrument> {
        self.by_token.get(&token).map(|&i| &self.instruments[i])
    }

    /// Looks up by exchange and symbol, ignoring case and surrounding spaces.
    pub fn by_symbol(&self, exchange: Exchange, tradingsymbol: &str) -> Option<&Instrument> {
        let key = (exchange, tradingsymbol.trim().to_ascii_uppercase());
        self.by_symbol.get(&key).map(|&i| &self.instruments[i])
    }

    /// Contract facts the Risk Gate needs, or `None` if the instrument is not in the master or its
    /// contract multiplier is unknown.
    pub fn meta(&self, exchange: Exchange, tradingsymbol: &str) -> Option<InstrumentMeta> {
        let inst = self.by_symbol(exchange, tradingsymbol)?;
        let underlying = underlying_of(inst);
        let contract_multiplier = default_contract_multiplier(inst.exchange, &underlying)?;
        Some(InstrumentMeta {
            is_option: matches!(
                inst.instrument_type.to_ascii_uppercase().as_str(),
                "CE" | "PE"
            ),
            underlying,
            contract_multiplier,
            tick_size: inst.tick_size,
        })
    }

    pub fn search(&self, query: &InstrumentSearchQuery) -> Vec<Instrument> {
        search_instruments(&self.instruments, query)
            .into_iter()
            .cloned()
            .collect()
    }
}

fn underlying_of(inst: &Instrument) -> String {
    inst.name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&inst.tradingsymbol)
        .to_ascii_uppercase()
}
