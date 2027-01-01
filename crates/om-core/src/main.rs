//! `om-core` headless daemon entrypoint.
//!
//! Launches a Paper-mode (default) local trading daemon bound to `~/.om/core.sock` (`0600`),
//! backed by SQLite WAL + HMAC-SHA256 audit anchor, `MarketHub`, `OffPathHistorySink`, and a
//! dedicated blocking `AccountActor`.

use chrono::Utc;
use om_broker::MarketCalendar;
use om_core::{
    spawn_account_actor, AccountActorConfig, CoreRouter, IpcServer, MarketHistoryBackendConfig,
    MarketHub, OffPathHistorySink,
};
use om_domain::{Money, OmConfig, TradingMode};
use om_market_history::InMemoryMarketHistoryStore;
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

fn default_om_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("OM_HOME") {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".om");
    }
    PathBuf::from(".om")
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("om-core fatal: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let om_dir = default_om_dir();
    std::fs::create_dir_all(&om_dir)
        .map_err(|e| format!("failed to create '{}': {e}", om_dir.display()))?;

    let socket_path = std::env::var("OM_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| om_dir.join("core.sock"));
    let account_id = std::env::var("OM_ACCOUNT_ID").unwrap_or_else(|_| "PAPER-DEFAULT".to_string());
    let allow_in_memory_history = std::env::var("OM_DEV_IN_MEMORY_HISTORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    let history_backend = if allow_in_memory_history {
        MarketHistoryBackendConfig::InMemory
    } else {
        let cfg = MarketHistoryBackendConfig::DuckDbParquet {
            data_dir: om_dir.join("market_data"),
        };
        cfg.validate_for_production()?;
        cfg
    };

    let history_store: Arc<dyn om_market_history::MarketHistoryStore> = match history_backend {
        MarketHistoryBackendConfig::InMemory => Arc::new(InMemoryMarketHistoryStore::new()),
        MarketHistoryBackendConfig::DuckDbParquet { data_dir } => {
            #[cfg(feature = "duckdb-history")]
            {
                let store = om_market_history_duckdb::DuckDbMarketHistoryStore::open(&data_dir)
                    .map_err(|e| format!("failed to open DuckDB market history store: {e}"))?;
                Arc::new(store)
            }
            #[cfg(not(feature = "duckdb-history"))]
            {
                let _ = data_dir;
                return Err(
                    "DuckDB/Parquet backend requires building om-core with `--features duckdb-history`; set OM_DEV_IN_MEMORY_HISTORY=1 for local Paper dev runs"
                        .into(),
                );
            }
        }
    };
    let history_sink = Arc::new(OffPathHistorySink::spawn(history_store, 8192));

    let config = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml"))
        .map_err(|e| format!("failed to load defaults.toml: {e}"))?;
    let calendar = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml"))
        .unwrap_or_default();
    let hub = Arc::new(MarketHub::new(
        config.risk.stale_price_threshold_secs,
        calendar.clone(),
        Some(Arc::clone(&history_sink)),
    ));

    // Open transactional SQLite ledger + HMAC-signed external audit anchor.
    let db_path = om_dir.join("ledger.db");
    let anchor_path = om_dir.join("audit.anchor");
    let hmac_key = SecretString::new(
        std::env::var("OM_AUDIT_HMAC_KEY")
            .unwrap_or_else(|_| "om-dev-local-paper-hmac-key-replace-via-keychain".into()),
    );
    let mut ledger = Ledger::open(
        &db_path,
        hmac_key,
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .map_err(|e| format!("failed to open SQLite ledger '{}': {e}", db_path.display()))?;

    let now_utc = Utc::now();
    if ledger
        .get_account(&account_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        let rec = AccountRecord {
            account_id: account_id.clone(),
            label: "Paper Trading Account".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("1000000.00").expect("valid capital"),
            is_halted: false,
            halt_reason: None,
            updated_utc: now_utc,
        };
        ledger
            .upsert_account(&rec)
            .map_err(|e| format!("failed to seed account '{account_id}': {e}"))?;
    }

    let paper_cfg = PaperEngineConfig::with_capital(
        &account_id,
        Money::from_str_exact("1000000.00").expect("valid capital"),
    );
    let paper_adapter = Arc::new(
        PaperBrokerAdapter::load_from_ledger(paper_cfg, calendar.clone(), &ledger, now_utc)
            .map_err(|e| format!("failed to initialize PaperBrokerAdapter: {e}"))?,
    );
    let paper_for_ticks = Arc::clone(&paper_adapter);
    let hub_for_ticks = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |tick| {
        if let Some(inst) = hub_for_ticks.find_instrument_by_token(tick.instrument_token) {
            let _ =
                paper_for_ticks.on_market_tick(inst.exchange, &inst.tradingsymbol, tick.clone());
        }
    }));

    let actor_cfg = AccountActorConfig {
        calendar,
        ..AccountActorConfig::paper_default(&account_id, config)
    };
    let (actor_guard, boot_report) = spawn_account_actor(
        actor_cfg,
        ledger,
        paper_adapter,
        Arc::clone(&hub),
        Some(Arc::clone(&history_sink)),
    )?;

    let mut router = CoreRouter::new(Arc::clone(&hub), Some(Arc::clone(&history_sink)));
    router.register_actor(actor_guard.handle());
    let server = IpcServer::bind(&socket_path, Arc::new(router))?;

    eprintln!(
        "om-core ready: socket={} account={} mode=Paper reconciled_at={}",
        socket_path.display(),
        account_id,
        boot_report.reconciled_utc.to_rfc3339()
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let ctrl_c_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = ctrl_c_tx.send(true);
    });

    server.serve(shutdown_rx).await?;
    actor_guard.shutdown();
    let _ = history_sink.flush_blocking();
    Ok(())
}
