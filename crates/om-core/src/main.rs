//! `om-core` headless daemon entrypoint.
//!
//! Safety & operational guarantees:
//! - Exclusive OS lock (`<OM_HOME>/.om.lock`) acquired BEFORE opening SQLite (`P0-3`).
//! - Audit HMAC-SHA256 key sourced from macOS Keychain (`ADR-14`, no hardcoded default!).
//! - Explicit market-history backend (`ADR-23`: DuckDB/Parquet default; `OM_DEV_IN_MEMORY_HISTORY=1`
//!   must be opted in explicitly for volatile dev sessions).
//! - Loads cached SQLite instruments (or `OM_INSTRUMENTS_CSV` / `~/.om/instruments.csv`) into
//!   both `MarketHub` and `PaperBrokerAdapter`, optionally seeds Paper quotes (`OM_PAPER_SEED_QUOTES`),
//!   and launches `KiteWsDriver` whenever Kite credentials are present in Keychain (`P1`).
//! - Attaches `PaperBrokerAdapter` to `AccountActorConfig` so simulated fills reach SQLite immediately (`P1`).
//! - Runs periodic 30-day tick retention pruning (`P2`) and handles both `SIGINT` & `SIGTERM` (`P2`).

use chrono::Utc;
use om_broker::{
    load_instruments_from_sqlite, parse_kite_instruments_csv, save_instruments_to_sqlite,
    MarketCalendar, MarketTick, TickMode,
};
use om_core::{
    spawn_account_actor, AccountActorConfig, CoreRouter, ExclusiveFileLock, IpcServer,
    KiteWsDriver, MarketHistoryBackendConfig, MarketHub, OffPathHistorySink, RetentionPolicy,
    KITE_WS_URL,
};
use om_domain::{Exchange, Money, OmConfig, Price, TradingMode};
use om_market_history::InMemoryMarketHistoryStore;
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{
    AccountRecord, FileAuditAnchor, KeychainError, Ledger, MacOsKeychainStore, SecretStore,
    SecretString,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

const KEYCHAIN_SERVICE: &str = "com.om.terminal";
const AUDIT_HMAC_KEYCHAIN_ITEM: &str = "om_audit_hmac_key";

fn default_om_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("OM_HOME") {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".om");
    }
    PathBuf::from(".om")
}

/// Loads the audit HMAC key from macOS Keychain (`ADR-14`), generating & storing one on first run.
/// Allows explicit `OM_AUDIT_HMAC_KEY` override ONLY when provided non-empty for headless dev/CI.
fn resolve_audit_hmac_key() -> Result<SecretString, String> {
    if let Ok(env_key) = std::env::var("OM_AUDIT_HMAC_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return Ok(SecretString::new(trimmed.to_string()));
        }
    }
    let keychain = MacOsKeychainStore::new(KEYCHAIN_SERVICE);
    match keychain.get_secret(AUDIT_HMAC_KEYCHAIN_ITEM) {
        Ok(secret) => Ok(secret),
        Err(KeychainError::NotFound(_)) => {
            let generated = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let secret = SecretString::new(generated);
            keychain
                .set_secret(AUDIT_HMAC_KEYCHAIN_ITEM, &secret)
                .map_err(|e| {
                    format!(
                        "failed to store new audit HMAC key in macOS Keychain (ADR-14): {e} \
                         (unlock Keychain or set OM_AUDIT_HMAC_KEY explicitly for headless dev)"
                    )
                })?;
            Ok(secret)
        }
        Err(e) => Err(format!(
            "failed to read audit HMAC key from macOS Keychain (ADR-14): {e} \
             (unlock Keychain or set OM_AUDIT_HMAC_KEY explicitly for headless dev)"
        )),
    }
}

fn load_instruments_into_hub_and_paper(
    om_dir: &Path,
    ledger: &mut Ledger,
    hub: &MarketHub,
    paper: &PaperBrokerAdapter,
) -> Result<usize, String> {
    let csv_path = std::env::var("OM_INSTRUMENTS_CSV")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let default_csv = om_dir.join("instruments.csv");
            default_csv.exists().then_some(default_csv)
        });

    let instruments = if let Some(path) = csv_path {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read instruments CSV '{}': {e}", path.display()))?;
        let today_ist = Utc::now().date_naive();
        let report = parse_kite_instruments_csv(&raw, today_ist)
            .map_err(|e| format!("failed to parse instruments CSV '{}': {e}", path.display()))?;
        save_instruments_to_sqlite(ledger.connection_mut(), &report.instruments)
            .map_err(|e| format!("failed to cache instruments in SQLite: {e}"))?;
        report.instruments
    } else {
        load_instruments_from_sqlite(ledger.connection())
            .map_err(|e| format!("failed to load cached instruments from SQLite: {e}"))?
    };

    let valid_date = instruments.iter().map(|i| i.valid_date).max();
    let count = instruments.len();
    for inst in &instruments {
        let is_opt = matches!(
            inst.instrument_type.to_ascii_uppercase().as_str(),
            "CE" | "PE"
        );
        let underlying = inst
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&inst.tradingsymbol);
        let mult = om_core::default_contract_multiplier(inst.exchange, underlying);
        paper.register_instrument_with_multiplier(
            inst.exchange,
            &inst.tradingsymbol,
            inst.instrument_token,
            is_opt,
            inst.tick_size,
            mult,
        );
    }
    hub.load_instruments(instruments, valid_date);
    Ok(count)
}

/// Optional offline Paper-mode quote seeding (`OM_PAPER_SEED_QUOTES="NSE:INFY=1500.00,NSE:TCS=4100.00"`).
fn seed_paper_quotes_from_env(hub: &MarketHub) {
    let Ok(raw) = std::env::var("OM_PAPER_SEED_QUOTES") else {
        return;
    };
    let now_utc = Utc::now();
    let now_mono = Instant::now();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((ex_sym, px_s)) = entry.split_once('=') else {
            continue;
        };
        let Some((ex_s, sym)) = ex_sym.split_once(':') else {
            continue;
        };
        let exchange = match ex_s.trim().to_ascii_uppercase().as_str() {
            "NSE" => Exchange::NSE,
            "BSE" => Exchange::BSE,
            "NFO" => Exchange::NFO,
            "BFO" => Exchange::BFO,
            "CDS" => Exchange::CDS,
            "MCX" => Exchange::MCX,
            _ => continue,
        };
        let Ok(price) = Price::from_str_exact(px_s.trim()) else {
            continue;
        };
        let Some(inst) = hub.find_instrument(exchange, sym) else {
            continue;
        };
        hub.ingest_tick(
            MarketTick {
                instrument_token: inst.instrument_token,
                mode: TickMode::Quote,
                tradable: true,
                last_price: price,
                last_traded_qty: Some(1),
                average_traded_price: Some(price),
                volume_traded: Some(1_000),
                total_buy_qty: Some(100),
                total_sell_qty: Some(100),
                open: Some(price),
                high: Some(price),
                low: Some(price),
                close: Some(price),
                oi: None,
                oi_day_high: None,
                oi_day_low: None,
                last_trade_time_utc: Some(now_utc),
                exchange_timestamp_utc: Some(now_utc),
                depth_buy: Vec::new(),
                depth_sell: Vec::new(),
                received_utc: now_utc,
            },
            now_mono,
        );
    }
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
    let _ = std::fs::set_permissions(&om_dir, std::fs::Permissions::from_mode(0o700));

    // P0-3: Acquire exclusive OS lock on OM_HOME BEFORE opening the SQLite ledger!
    let _home_lock = ExclusiveFileLock::acquire_om_home(&om_dir)?;

    let socket_path = std::env::var("OM_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| om_dir.join("core.sock"));
    let account_id = std::env::var("OM_ACCOUNT_ID").unwrap_or_else(|_| "PAPER-DEFAULT".to_string());

    // P1 / ADR-23: NEVER silently default to in-memory history! Explicit dev opt-in only.
    let explicit_in_memory = std::env::var("OM_DEV_IN_MEMORY_HISTORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let history_backend = if explicit_in_memory {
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
                    "durable DuckDB/Parquet history requires building om-core with `--features duckdb-history` (ADR-23); \
                     for volatile dev runs, set OM_DEV_IN_MEMORY_HISTORY=1 explicitly"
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

    // P1 / ADR-14: Audit HMAC key from macOS Keychain (zero hardcoded fallback).
    let db_path = om_dir.join("ledger.db");
    let anchor_path = om_dir.join("audit.anchor");
    let hmac_key = resolve_audit_hmac_key()?;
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

    // P1: Load cached SQLite instruments (or CSV) into MarketHub + PaperBrokerAdapter on startup!
    let loaded_instruments =
        load_instruments_into_hub_and_paper(&om_dir, &mut ledger, &hub, &paper_adapter)?;

    let paper_for_ticks = Arc::clone(&paper_adapter);
    let hub_for_ticks = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |tick| {
        if let Some(inst) = hub_for_ticks.find_instrument_by_token(tick.instrument_token) {
            let _ =
                paper_for_ticks.on_market_tick(inst.exchange, &inst.tradingsymbol, tick.clone());
        }
    }));

    seed_paper_quotes_from_env(&hub);

    let actor_cfg = AccountActorConfig {
        calendar,
        ..AccountActorConfig::paper_default(&account_id, config)
    }
    .with_paper_adapter(Arc::clone(&paper_adapter));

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

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // P1: Spawn live KiteWsDriver automatically whenever Kite API key + Keychain access token exist.
    let mut ws_task = None;
    if let Ok(api_key) = std::env::var("OM_KITE_API_KEY") {
        let api_key = api_key.trim().to_string();
        if !api_key.is_empty() {
            let keychain = MacOsKeychainStore::new(KEYCHAIN_SERVICE);
            let token_item = format!("kite_access_token_{account_id}");
            if let Ok(access_token) = keychain
                .get_secret(&token_item)
                .or_else(|_| keychain.get_secret("kite_access_token"))
            {
                let ws_url = format!(
                    "{KITE_WS_URL}?api_key={api_key}&access_token={}",
                    access_token.expose_secret()
                );
                let driver = KiteWsDriver::new(ws_url, Arc::clone(&hub), Vec::new(), "full");
                ws_task = Some(tokio::spawn(driver.run(shutdown_rx.clone())));
            }
        }
    }

    // P2: Periodic 30-day rolling tick retention pruning off-path.
    let retention_sink = Arc::clone(&history_sink);
    let mut retention_rx = shutdown_rx.clone();
    let retention_task = tokio::spawn(async move {
        let policy = RetentionPolicy::default();
        loop {
            let sink_c = Arc::clone(&retention_sink);
            let _ = tokio::task::spawn_blocking(move || sink_c.apply_retention(policy, Utc::now()))
                .await;
            tokio::select! {
                _ = retention_rx.changed() => {
                    if *retention_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(6 * 3600)) => {}
            }
        }
    });

    eprintln!(
        "om-core ready: socket={} account={} mode=Paper instruments={} reconciled_at={}",
        socket_path.display(),
        account_id,
        loaded_instruments,
        boot_report.reconciled_utc.to_rfc3339()
    );

    // P2: Handle BOTH SIGINT (Ctrl-C) AND SIGTERM (`kill <pid>`) for clean shutdown!
    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
        let _ = sig_tx.send(true);
    });

    server.serve(shutdown_rx).await?;
    let _ = shutdown_tx.send(true);
    if let Some(t) = ws_task {
        let _ = t.await;
    }
    let _ = retention_task.await;
    actor_guard.shutdown();
    let _ = history_sink.flush_blocking();
    Ok(())
}
