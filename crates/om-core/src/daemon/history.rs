//! Opening the market history store (`ADR-23`).

use super::settings::Settings;
use om_core::MarketHistoryBackendConfig;
use om_market_history::{InMemoryMarketHistoryStore, MarketHistoryStore};
use std::path::Path;
use std::sync::Arc;

pub fn open(settings: &Settings) -> Result<Arc<dyn MarketHistoryStore>, String> {
    if settings.in_memory_history {
        return Ok(Arc::new(InMemoryMarketHistoryStore::new()));
    }
    let data_dir = settings.history_dir();
    MarketHistoryBackendConfig::DuckDbParquet {
        data_dir: data_dir.clone(),
    }
    .validate_for_production()?;
    open_durable(&data_dir)
}

#[cfg(feature = "duckdb-history")]
fn open_durable(data_dir: &Path) -> Result<Arc<dyn MarketHistoryStore>, String> {
    let store = om_market_history_duckdb::DuckDbMarketHistoryStore::open(data_dir)
        .map_err(|e| format!("cannot open market history: {e}"))?;
    Ok(Arc::new(store))
}

#[cfg(not(feature = "duckdb-history"))]
fn open_durable(_data_dir: &Path) -> Result<Arc<dyn MarketHistoryStore>, String> {
    Err(
        "this build has no durable market history. Build om-core with `--features duckdb-history`, \
         or set OM_DEV_IN_MEMORY_HISTORY=1 to accept losing history when it stops"
            .into(),
    )
}
