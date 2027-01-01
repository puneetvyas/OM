//! `om-core` daemon. Starts each part in dependency order and stops them in reverse.

mod daemon;

use chrono::Utc;
use daemon::settings::Settings;
use daemon::{background, demo, history, instruments, kite, paper, secrets};
use om_broker::MarketCalendar;
use om_core::{
    spawn_account_actor, AccountActorConfig, CoreRouter, ExclusiveFileLock, IpcServer, MarketHub,
    OffPathHistorySink, RetentionPolicy,
};

use om_domain::{Money, OmConfig, TradingMode};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use tokio::sync::watch;

const HISTORY_QUEUE: usize = 8_192;

/// Capital of a new Paper account, in rupees.
const PAPER_CAPITAL: i64 = 1_000_000;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("om-core fatal: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let settings = Settings::from_env()?;
    let home = settings.home.display();
    std::fs::create_dir_all(&settings.home).map_err(|e| format!("cannot create '{home}': {e}"))?;
    std::fs::set_permissions(&settings.home, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot make '{home}' private: {e}"))?;
    // Held until the process ends. Two daemons on one ledger would both think they own it.
    let _home_lock = ExclusiveFileLock::acquire_om_home(&settings.home)?;

    let config = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml"))
        .map_err(|e| format!("cannot read defaults.toml: {e}"))?;
    let mut calendar = MarketCalendar::from_toml_str(include_str!("../../../config/holidays.toml"))
        .map_err(|e| format!("cannot read holidays.toml: {e}"))?;
    if settings.demo {
        demo::open_market_all_week(&mut calendar);
    }

    let history_sink = Arc::new(OffPathHistorySink::spawn(
        history::open(&settings)?,
        HISTORY_QUEUE,
    ));
    let retention = RetentionPolicy {
        max_tick_days: config.general.tick_retention_days,
    };
    let hub = Arc::new(
        MarketHub::new(
            config.risk.stale_price_threshold_secs,
            calendar.clone(),
            Some(Arc::clone(&history_sink)),
        )
        .with_max_subscriptions(config.broker.zerodha_limits.max_ws_instruments_per_conn as usize),
    );
    let mut ledger = open_ledger(&settings)?;
    let capital = ensure_account(&mut ledger, &settings.account_id)?;
    if settings.demo {
        let sample = demo::instruments()?.instruments;
        let valid_date = sample.first().map(|i| i.valid_date);
        hub.load_instruments(sample, valid_date);
    } else {
        instruments::load(settings.instruments_csv.as_deref(), &ledger, &hub)?;
    }
    let broker = paper::open(&settings, capital, calendar.clone(), &ledger, &hub)?;
    let quotes = settings
        .simulated_quotes
        .clone()
        .or_else(|| settings.demo.then(demo::quotes));
    let simulated = quotes
        .as_deref()
        .map(|raw| paper::SimulatedPrices::parse(raw, &hub))
        .transpose()?;
    if let Some(prices) = &simulated {
        prices.publish(&hub);
    }

    let (account, boot_report) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            ..AccountActorConfig::paper_default(&settings.account_id, config)
        },
        ledger,
        broker,
        Arc::clone(&hub),
        Some(Arc::clone(&history_sink)),
    )?;
    let mut router = CoreRouter::new(Arc::clone(&hub), Some(Arc::clone(&history_sink)));
    router.register_actor(account.handle());
    let server = IpcServer::bind(&settings.socket, Arc::new(router))?;

    let (shutdown_tx, shutdown) = watch::channel(false);
    let mut jobs = vec![
        tokio::spawn(background::prune_history(
            Arc::clone(&history_sink),
            retention,
            shutdown.clone(),
        )),
        tokio::spawn(background::store_candles(
            Arc::clone(&hub),
            shutdown.clone(),
        )),
    ];
    jobs.extend(simulated.map(|p| tokio::spawn(p.run(Arc::clone(&hub), shutdown.clone()))));
    jobs.extend(kite::start(
        settings.kite_api_key.as_deref(),
        &settings.account_id,
        &hub,
        shutdown.clone(),
    ));
    background::shut_down_on_signal(shutdown_tx.clone()).await?;

    eprintln!(
        "om-core ready: socket={} account={} mode=Paper{} instruments={} reconciled_at={}",
        settings.socket.display(),
        settings.account_id,
        if settings.demo {
            " demo=sample-data"
        } else {
            ""
        },
        hub.instruments().len(),
        boot_report.reconciled_utc.to_rfc3339()
    );
    if let Some(reason) = &boot_report.auto_halt_triggered {
        eprintln!("om-core: trading is halted: {reason:?}");
    }

    let served = server.serve(shutdown).await;
    let _ = shutdown_tx.send(true);
    for job in jobs {
        let _ = job.await;
    }
    account.shutdown();
    hub.store_all_candles(Utc::now());
    if let Err(e) = history_sink.flush_blocking() {
        eprintln!("om-core: market history was not fully saved: {e}");
    }
    served
}

fn open_ledger(settings: &Settings) -> Result<Ledger, String> {
    let path = settings.ledger_path();
    let key = if settings.demo {
        demo::audit_key()
    } else {
        secrets::audit_key(path.exists())?
    };
    let anchor = FileAuditAnchor::new(settings.anchor_path());
    Ledger::open(&path, key, Box::new(anchor))
        .map_err(|e| format!("cannot open ledger '{}': {e}", path.display()))
}

/// Creates the Paper account on first run. Returns its capital.
fn ensure_account(ledger: &mut Ledger, account_id: &str) -> Result<Money, String> {
    let existing = ledger
        .get_account(account_id)
        .map_err(|e| format!("cannot read account '{account_id}': {e}"))?;
    if let Some(account) = existing {
        return Ok(account.bod_capital);
    }
    let bod_capital = Money::new(PAPER_CAPITAL.into());
    ledger
        .upsert_account(&AccountRecord {
            account_id: account_id.to_string(),
            label: "Paper Trading Account".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital,
            is_halted: false,
            halt_reason: None,
            updated_utc: Utc::now(),
        })
        .map_err(|e| format!("cannot create account '{account_id}': {e}"))?;
    Ok(bod_capital)
}
