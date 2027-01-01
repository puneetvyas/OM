//! How many units of the underlying one quoted unit of a contract stands for.

use om_domain::Exchange;
use rust_decimal::Decimal;

/// Value multiplier for a contract, or `None` if this table does not know it.
///
/// Zerodha's instrument file does not carry this number: its `lot_size` for an MCX contract is the
/// order multiple, not the contract size. Assuming 1 for an unknown MCX or CDS contract would
/// understate its exposure, in some cases by a factor of thousands, so unknown stays unknown and
/// new positions in it are refused. Add a row here to support another contract.
pub fn default_contract_multiplier(exchange: Exchange, underlying: &str) -> Option<Decimal> {
    let name = underlying.trim().to_ascii_uppercase();
    let units: i64 = match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => 1,
        Exchange::CDS => match name.as_str() {
            "USDINR" | "EURINR" | "GBPINR" | "JPYINR" => 1_000,
            _ => return None,
        },
        Exchange::MCX => match name.as_str() {
            "CRUDEOIL" => 100,
            "CRUDEOILM" => 10,
            "NATURALGAS" => 1_250,
            "NATGASMINI" => 250,
            "GOLD" => 100,
            "GOLDM" => 10,
            "GOLDGUINEA" | "GOLDPETAL" | "SILVERMIC" => 1,
            "SILVER" => 30,
            "SILVERM" => 5,
            "COPPER" => 2_500,
            "ZINC" | "LEAD" | "ALUMINIUM" => 5_000,
            "ZINCMINI" | "LEADMINI" | "ALUMINI" => 1_000,
            _ => return None,
        },
    };
    Some(Decimal::from(units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_commodity_or_currency_contract_has_no_multiplier() {
        assert_eq!(default_contract_multiplier(Exchange::MCX, "COTTON"), None);
        assert_eq!(default_contract_multiplier(Exchange::CDS, "EURUSD"), None);
        assert_eq!(
            default_contract_multiplier(Exchange::NFO, "ANYTHING"),
            Some(Decimal::ONE)
        );
    }
}
