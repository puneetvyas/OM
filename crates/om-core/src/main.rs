//! `om-core` daemon. Starts each part in dependency order and stops them in reverse.

mod daemon;

use chrono::Utc;
use daemon::settings::Settings;
use daemon::{background, demo, history, instruments, kite, paper, secrets};
use om_broker::{CurlHttpTransport, KiteSessionManager, MarketCalendar};
use om_core::{
    spawn_account_actor, AccountActorConfig, AccountActorHandle, BackupServiceConfig, CoreRouter,
    DemoDeviceAuthenticator, DeviceAuthenticator, ExclusiveFileLock, IpcServer,
    KiteOAuthSessionController, LiveFeedAuth, MacOsDeviceAuthenticator, MarketHub,
    OffPathHistorySink, PaperSnapshotProvider, RetentionPolicy, SessionController,
};
use om_domain::{Money, OmConfig, TradingMode};
use om_storage::{
    check_incomplete_restore_cutover, restore_encrypted_backup, AccountRecord, FileAuditAnchor,
    Ledger, SecretString,
};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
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
    if let Some(code) = maybe_run_cli_utility(&settings)? {
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    let home = settings.home.display();
    std::fs::create_dir_all(&settings.home).map_err(|e| format!("cannot create '{home}': {e}"))?;
    std::fs::set_permissions(&settings.home, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot make '{home}' private: {e}"))?;
    // Held until the process ends. Two daemons on one ledger would both think they own it.
    let _home_lock = ExclusiveFileLock::acquire_om_home(&settings.home)?;
    // Refuse to start or create an empty ledger if an earlier `--restore` cutover was interrupted
    // (`C2-1`, `X1-11`).
    check_incomplete_restore_cutover(&settings.home)
        .map_err(|e| format!("refusing startup: {e}"))?;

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
    let (mut ledger, audit_key) = open_ledger(&settings)?;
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

    let (feed_auth_tx, feed_auth_rx) = watch::channel::<Option<LiveFeedAuth>>(None);
    let login_audit_actor: Arc<OnceLock<AccountActorHandle>> = Arc::new(OnceLock::new());
    let session_controller: Option<Arc<dyn SessionController>> = (!settings.demo).then(|| {
        let audit_actor = Arc::clone(&login_audit_actor);
        let ctl = KiteOAuthSessionController::new(
            Arc::new(secrets::keychain_store()),
            Arc::new(CurlHttpTransport::default()),
        )
        .with_callback_port(settings.kite_callback_port)
        .with_feed_auth_channel(feed_auth_tx.clone())
        .with_audit_hook(Arc::new(move |_acct, _mode, res| {
            if let Ok(info) = res {
                if let Some(handle) = audit_actor.get() {
                    handle.record_session_logged_in(
                        info.user_id.clone(),
                        format!("{:?}", info.state),
                    );
                }
            }
        }));
        if let Some(active) =
            ctl.load_active_feed_auth(&settings.account_id, TradingMode::Paper, Utc::now())
        {
            let _ = feed_auth_tx.send(Some(active));
        }
        Arc::new(ctl) as Arc<dyn SessionController>
    });

    let device_authenticator: Arc<dyn DeviceAuthenticator> = if settings.demo {
        Arc::new(DemoDeviceAuthenticator)
    } else {
        MacOsDeviceAuthenticator::shared()
    };

    let paper_for_backup = Arc::clone(&broker);
    let paper_filename = settings
        .paper_book_path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("paper-{}.json", settings.account_id));
    let paper_snapshot_provider: PaperSnapshotProvider = Arc::new(move |now_utc| {
        let json = paper_for_backup
            .export_saved_json(now_utc)
            .map_err(|e| e.to_string())?;
        Ok((paper_filename.clone(), json.into_bytes()))
    });
    let backup_service = BackupServiceConfig {
        db_path: settings.ledger_path(),
        anchor_path: Some(settings.anchor_path()),
        protected_dir: Some(settings.home.clone()),
        audit_key,
        paper_snapshot_provider: Some(paper_snapshot_provider),
    };

    let (account, boot_report) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            session_controller,
            device_authenticator,
            backup_service: Some(backup_service),
            protected_home_dir: Some(settings.home.clone()),
            ..AccountActorConfig::paper_default(&settings.account_id, config)
        },
        ledger,
        broker,
        Arc::clone(&hub),
        Some(Arc::clone(&history_sink)),
    )?;
    let _ = login_audit_actor.set(account.handle());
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
    if !settings.demo {
        jobs.push(kite::spawn_supervisor(
            feed_auth_rx,
            Arc::clone(&hub),
            shutdown.clone(),
        ));
    }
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

fn open_ledger(settings: &Settings) -> Result<(Ledger, SecretString), String> {
    let path = settings.ledger_path();
    let key = if settings.demo {
        demo::audit_key()
    } else {
        secrets::audit_key(path.exists())?
    };
    let anchor = FileAuditAnchor::new(settings.anchor_path());
    let ledger = Ledger::open(&path, key.clone(), Box::new(anchor))
        .map_err(|e| format!("cannot open ledger '{}': {e}", path.display()))?;
    Ok((ledger, key))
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

/// Handles one-shot `om-core` maintenance utilities while keeping OS Keychain access strictly
/// inside `om-core`:
/// - `om-core --restore <backup_path> [--restore-dir <dir>] [--force]` (`SEC-3`)
/// - `om-core --store-kite-credentials [--mode paper|live]` (`ACC-1`, `SEC-1`)
fn maybe_run_cli_utility(settings: &Settings) -> Result<Option<i32>, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Ok(None);
    }
    let mut backup_path: Option<PathBuf> = None;
    let mut restore_dir: Option<PathBuf> = None;
    let mut force = false;
    let mut store_kite_creds = false;
    let mut cred_mode = TradingMode::Paper;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--restore" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--restore requires a backup file path".to_string())?;
                backup_path = Some(PathBuf::from(p));
            }
            "--restore-dir" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--restore-dir requires a target directory".to_string())?;
                restore_dir = Some(PathBuf::from(p));
            }
            "--force" => force = true,
            "--store-kite-credentials" => store_kite_creds = true,
            "--mode" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--mode requires 'paper' or 'live'".to_string())?;
                cred_mode = match raw.to_ascii_lowercase().as_str() {
                    "paper" => TradingMode::Paper,
                    "live" => TradingMode::Live,
                    other => {
                        return Err(format!("invalid --mode '{other}' (expected paper or live)"));
                    }
                };
            }
            other => {
                return Err(format!(
                    "unknown argument '{other}' (supported: --restore <path> [--restore-dir <dir>] [--force] | --store-kite-credentials [--mode paper|live])"
                ));
            }
        }
        i += 1;
    }

    if store_kite_creds && backup_path.is_some() {
        return Err("cannot combine --store-kite-credentials with --restore".into());
    }

    if store_kite_creds {
        let api_key = std::env::var("OM_KITE_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                "set OM_KITE_API_KEY and OM_KITE_API_SECRET in the environment (secrets are never accepted as CLI flags)".to_string()
            })?;
        let api_secret = std::env::var("OM_KITE_API_SECRET")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                "set OM_KITE_API_SECRET in the environment (secrets are never accepted as CLI flags)".to_string()
            })?;
        let keychain = secrets::keychain_store();
        let mgr = KiteSessionManager::new(&settings.account_id, cred_mode, "06:00", &keychain)
            .map_err(|e| format!("cannot initialize Kite session manager: {e}"))?;
        mgr.store_app_credentials(&SecretString::new(api_key), &SecretString::new(api_secret))
            .map_err(|e| format!("cannot store Kite app credentials in Keychain: {e}"))?;
        println!(
            "{}",
            serde_json::json!({
                "stored": true,
                "account_id": settings.account_id,
                "mode": cred_mode,
                "callback_url": format!("http://127.0.0.1:{}/callback", settings.kite_callback_port),
            })
        );
        return Ok(Some(0));
    }

    let Some(path) = backup_path else {
        return Err("missing --restore <path> or --store-kite-credentials".into());
    };
    let target_dir = restore_dir.unwrap_or_else(|| settings.home.clone());
    std::fs::create_dir_all(&target_dir).map_err(|e| {
        format!(
            "cannot create restore directory '{}': {e}",
            target_dir.display()
        )
    })?;
    // Acquire the OM home lock before touching live ledger files so restore is refused while
    // `om-core` is running against the same directory (`C1-2`, `X1-10`).
    let _home_lock = ExclusiveFileLock::acquire_om_home(&target_dir)?;
    let key = if settings.demo {
        demo::audit_key()
    } else {
        secrets::audit_key(true)?
    };
    let ver = restore_encrypted_backup(&path, &target_dir, &key, force)
        .map_err(|e| format!("restore failed: {e}"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&ver).unwrap_or_else(|_| format!("{ver:?}"))
    );
    Ok(Some(0))
}
