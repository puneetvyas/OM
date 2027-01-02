//! End-to-end Phase 1D-2 integration tests driving `tt` CLI commands over a real `om-core`
//! Unix domain socket (`CLI-1..8`, `STP-1..6`, `ACT-2`).

use chrono::Utc;
use clap::Parser;
use om_broker::{MarketCalendar, MarketTick, TickMode};
use om_core::{spawn_account_actor, AccountActorConfig, CoreRouter, MarketHub, OffPathHistorySink};
use om_domain::{Exchange, Instrument, Money, OmConfig, Price, TradingMode};
use om_ipc::{exit_codes, IpcTransportError};
use om_market_history::{InMemoryMarketHistoryStore, MarketHistoryStore};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig, PaperFault};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tt::{execute_cli_with_sender, execute_cli_with_typed_sender, Cli};
use uuid::Uuid;

fn test_config() -> OmConfig {
    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).expect("defaults.toml")
}

fn infy_inst() -> Instrument {
    Instrument {
        instrument_token: 408065,
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        name: Some("INFOSYS".into()),
        instrument_type: "EQ".into(),
        segment: "NSE".into(),
        expiry: None,
        strike: None,
        lot_size: 1,
        tick_size: Decimal::new(5, 2),
        valid_date: Utc::now().date_naive(),
    }
}

fn run_tt_via_router(
    rt_handle: &tokio::runtime::Handle,
    router: &Arc<CoreRouter>,
    account: &str,
    args: &[&str],
) -> (u8, String, String) {
    let mut argv: Vec<String> = vec!["tt".into(), "--account".into(), account.into()];
    argv.extend(args.iter().map(|s| (*s).to_string()));
    let cli = Cli::try_parse_from(argv).expect("valid CLI args");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = execute_cli_with_sender(cli, &mut out, &mut err, |req| {
        Ok(rt_handle.block_on(router.dispatch(req.clone())))
    });
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[tokio::test]
async fn tt_cli_end_to_end_preview_idempotency_exit_codes_halt_resume_flatten_doctor() {
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let dir: PathBuf = PathBuf::from("/tmp").join(format!("om-tt-{short}"));
    std::fs::create_dir_all(&dir).unwrap();
    let account = "PAPER-CLI";

    let mem_store = Arc::new(InMemoryMarketHistoryStore::new());
    let sink = Arc::new(OffPathHistorySink::spawn(
        mem_store as Arc<dyn MarketHistoryStore>,
        128,
    ));
    let now = Utc::now();
    let mut calendar = MarketCalendar::default();
    let today = now.with_timezone(&om_broker::ist_offset()).date_naive();
    let last = chrono::NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
    for date in today.iter_days().take(2) {
        calendar.holidays.remove(&(Exchange::NSE, date));
        calendar.add_special_session(Exchange::NSE, date, chrono::NaiveTime::MIN, last);
    }

    let hub = Arc::new(MarketHub::new(5, calendar.clone(), Some(Arc::clone(&sink))));
    hub.load_instruments(vec![infy_inst()], Some(today));

    let mut ledger = Ledger::open(
        dir.join("ledger.db"),
        SecretString::new("cli-test-hmac-key"),
        Box::new(FileAuditAnchor::new(dir.join("audit.anchor"))),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: account.into(),
            label: "CLI Paper".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));

    let paper_tick = Arc::clone(&paper);
    let hub_tick = Arc::clone(&hub);
    hub.register_tick_observer(Arc::new(move |tick| {
        if let Some(inst) = hub_tick.find_instrument_by_token(tick.instrument_token) {
            let _ = paper_tick.on_market_tick(inst.exchange, &inst.tradingsymbol, tick.clone());
        }
    }));

    // Seed a fresh tick for INFY @ 1500.00.
    hub.ingest_tick(
        MarketTick {
            instrument_token: 408065,
            mode: TickMode::Quote,
            tradable: true,
            last_price: Price::from_str_exact("1500.00").unwrap(),
            last_traded_qty: Some(10),
            average_traded_price: Some(Price::from_str_exact("1500.00").unwrap()),
            volume_traded: Some(100_000),
            total_buy_qty: Some(500),
            total_sell_qty: Some(500),
            open: Some(Price::from_str_exact("1495.00").unwrap()),
            high: Some(Price::from_str_exact("1505.00").unwrap()),
            low: Some(Price::from_str_exact("1490.00").unwrap()),
            close: Some(Price::from_str_exact("1492.00").unwrap()),
            oi: None,
            oi_day_high: None,
            oi_day_low: None,
            last_trade_time_utc: None,
            exchange_timestamp_utc: None,
            depth_buy: Vec::new(),
            depth_sell: Vec::new(),
            received_utc: Utc::now(),
        },
        Instant::now(),
    );

    let (actor_guard, _) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            ..AccountActorConfig::paper_default(account, test_config())
        },
        ledger,
        Arc::clone(&paper) as Arc<dyn om_broker::BrokerAdapter>,
        Arc::clone(&hub),
        Some(Arc::clone(&sink)),
    )
    .expect("spawn actor");

    let mut router = CoreRouter::new(Arc::clone(&hub), Some(Arc::clone(&sink)));
    router.register_actor(actor_guard.handle());
    let router = Arc::new(router);
    let rt_handle = tokio::runtime::Handle::current();

    // Helper closure running `run_tt_via_router` on blocking pool so Tokio stays responsive.
    let call = |args: Vec<&'static str>| {
        let router_c = Arc::clone(&router);
        let rt_c = rt_handle.clone();
        async move {
            tokio::task::spawn_blocking(move || run_tt_via_router(&rt_c, &router_c, account, &args))
                .await
                .unwrap()
        }
    };

    // 1. `tt completions zsh` works locally without daemon.
    let (code, out, _) = call(vec!["completions", "zsh"]).await;
    assert_eq!(code, exit_codes::OK);
    assert!(out.contains("#compdef tt"));

    // 2. `tt quote NSE:INFY --json` and `tt instruments search INFY --json`.
    let (code, out, _) = call(vec!["quote", "NSE:INFY", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["data"]["last_price"], "1500.00");

    let (code, out, _) = call(vec!["instruments", "search", "INFY", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["data"]["count"], 1);

    // 3. Preview-first (`CLI-3`): without `--confirm`, exit 0 and zero orders persisted!
    let (code, out, _) = call(vec![
        "order", "buy", "NSE:INFY", "--qty", "10", "--type", "LIMIT", "--price", "1500.00",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["data"]["preview"], true);

    let (code, out, _) = call(vec!["order", "list", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["data"]["count"], 0, "preview must never persist orders");

    // 4. Confirmed placement with `--request-id` (`CLI-6`, `ACT-2`) + idempotent replay!
    let (code, out, _) = call(vec![
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "10",
        "--type",
        "LIMIT",
        "--price",
        "1500.00",
        "--confirm",
        "--confirm-warnings",
        "--request-id",
        "req-e2e-42",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "order place failed: {out}");
    let v1: serde_json::Value = serde_json::from_str(&out).unwrap();
    let id1 = v1["data"]["internal_id"].as_str().unwrap().to_string();

    let (code, out, _) = call(vec![
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "10",
        "--type",
        "LIMIT",
        "--price",
        "1500.00",
        "--confirm",
        "--confirm-warnings",
        "--request-id",
        "req-e2e-42",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK);
    let v2: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v2["data"]["idempotent_replay"], true);
    assert_eq!(v2["data"]["internal_id"], id1);

    // 5. Risk block (`RSK-1`: 100 shares * 1500 = 150,000 > 10% of 1,000,000 = 100,000) -> exit 3!
    let (code, out, err) = call(vec![
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "100",
        "--type",
        "LIMIT",
        "--price",
        "1500.00",
        "--confirm",
        "--confirm-warnings",
        "--json",
    ])
    .await;
    assert_eq!(
        code,
        exit_codes::BLOCKED,
        "expected exit 3: out={out} err={err}"
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["exit_code"], 3);
    assert!(err.contains("RISK_BLOCKED"), "diagnostic must go to stderr");

    // 6. Broker rejection (`PaperFault::Reject`) -> exit 4!
    paper.inject_place_fault(PaperFault::Reject {
        plain_reason: "Insufficient margin".into(),
        raw_reason: "RMS:Margin Exceeds".into(),
    });
    let (code, out, _) = call(vec![
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "2",
        "--type",
        "LIMIT",
        "--price",
        "1495.00",
        "--confirm",
        "--confirm-warnings",
        "--request-id",
        "req-reject-4",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::BROKER_REJECTED, "expected exit 4: {out}");

    // 7. Ambiguous broker reply (`PaperFault::AmbiguousAcceptedOnExchange`):
    //    First hits RSK-7 duplicate warning (same qty=2 within 3s without --note), saving a Draft,
    //    then `tt order confirm-draft <ID> --note "..."` submits it and returns exit 7 (UNKNOWN_ORDER)!
    paper.inject_place_fault(PaperFault::AmbiguousAcceptedOnExchange(
        "simulated timeout after exchange accept".into(),
    ));
    let (code, out, _) = call(vec![
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "2",
        "--type",
        "LIMIT",
        "--price",
        "1490.00",
        "--confirm",
        "--request-id",
        "req-unknown-7",
        "--json",
    ])
    .await;
    assert_eq!(
        code,
        exit_codes::BLOCKED,
        "expected RSK-7 warn draft: {out}"
    );
    let v_warn: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v_warn["error"]["code"], "RISK_WARN_CONFIRM_REQUIRED");
    let draft_id: &'static str = Box::leak(
        v_warn["error"]["detail"]["draft_internal_id"]
            .as_str()
            .unwrap()
            .to_string()
            .into_boxed_str(),
    );

    // `CLI-1..3`: `confirm-draft` without `--confirm` previews only!
    let (code, out, _) = call(vec![
        "order",
        "confirm-draft",
        draft_id,
        "--note",
        "intentional second slice",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "expected preview: {out}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["data"]["preview"],
        true
    );

    let (code, out, _) = call(vec![
        "order",
        "confirm-draft",
        draft_id,
        "--confirm",
        "--note",
        "intentional second slice",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::UNKNOWN_ORDER, "expected exit 7: {out}");

    // `tt reconcile --json` matches the Unknown order via Tier-1 client_tag!
    let (code, out, _) = call(vec!["reconcile", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    let vr: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        vr["data"]["matched_unknown_tier1"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 8. Immediate `tt risk halt` (NO `--confirm` required, `STP-1`, `CLI-3`)!
    let (code, out, _) = call(vec!["risk", "halt", "--note", "Emergency drill", "--json"]).await;
    assert_eq!(code, exit_codes::OK, "halt failed: {out}");
    let (code, out, _) = call(vec!["risk", "status", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["data"]["is_halted"],
        true
    );

    // 9. `tt risk resume` requires `--confirm` (`STP-5`).
    let (code, out, _) = call(vec!["risk", "resume", "--note", "Verified", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["data"]["preview"],
        true
    );

    let (code, out, _) = call(vec![
        "risk",
        "resume",
        "--note",
        "Verified",
        "--confirm",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "resume failed: {out}");
    let (code, out, _) = call(vec!["risk", "status", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["data"]["is_halted"],
        false
    );

    // 10. `tt doctor --json` surfaces premarket + audit_chain.ok + history_sink!
    let (code, out, _) = call(vec!["doctor", "--json"]).await;
    assert_eq!(code, exit_codes::OK);
    let vd: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(vd["data"]["audit_chain"]["ok"], true);
    assert_eq!(vd["data"]["executor_recovered"], true);

    // 11. `tt risk flatten --confirm --note "EOD close" --json` runs cleanly!
    let (code, out, _) = call(vec![
        "risk",
        "flatten",
        "--confirm",
        "--note",
        "EOD close",
        "--json",
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "flatten failed: {out}");

    // 12. Transport unavailable before send returns exit code 6 (`INFRA_ERROR`).
    let cli = Cli::try_parse_from(["tt", "--account", account, "ping", "--json"]).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = execute_cli_with_sender(cli, &mut out, &mut err, |_| {
        Err("simulated socket unreachable".into())
    });
    assert_eq!(code, exit_codes::INFRA_ERROR);

    // 13. Post-send timeout on a confirmed order returns exit code 7 (`UNKNOWN_ORDER`),
    //     auto-generates a `tt-...` request_id, and prints it on stderr + JSON detail!
    let cli = Cli::try_parse_from([
        "tt",
        "--account",
        account,
        "order",
        "buy",
        "NSE:INFY",
        "--qty",
        "5",
        "--type",
        "LIMIT",
        "--price",
        "1500.00",
        "--confirm",
        "--json",
    ])
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = tt::execute_cli_with_typed_sender(cli, &mut out, &mut err, |_| {
        Err(om_ipc::IpcTransportError::AmbiguousAfterSend(
            "simulated IPC read timeout after sending order".into(),
        ))
    });
    assert_eq!(code, exit_codes::UNKNOWN_ORDER);
    let out_s = String::from_utf8(out).unwrap();
    let err_s = String::from_utf8(err).unwrap();
    assert!(
        err_s.contains("request_id=tt-"),
        "must auto-generate and print request_id to stderr: {err_s}"
    );
    let v_to: serde_json::Value = serde_json::from_str(&out_s).unwrap();
    assert_eq!(v_to["exit_code"], 7);
    assert!(v_to["error"]["detail"]["request_id"]
        .as_str()
        .unwrap()
        .starts_with("tt-"));

    actor_guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tt_cli_phase_1f_lock_unlock_backup_verify_and_human_tables() {
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let dir: PathBuf = PathBuf::from("/tmp").join(format!("om-tt-1f-{short}"));
    std::fs::create_dir_all(&dir).unwrap();
    let account = "PAPER-1F-CLI";
    let now = Utc::now();

    let mut calendar = MarketCalendar::default();
    let today = now.with_timezone(&om_broker::ist_offset()).date_naive();
    let last = chrono::NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
    for date in today.iter_days().take(2) {
        calendar.holidays.remove(&(Exchange::NSE, date));
        calendar.add_special_session(Exchange::NSE, date, chrono::NaiveTime::MIN, last);
    }

    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    hub.load_instruments(vec![infy_inst()], Some(today));
    let mut ledger = Ledger::open(
        dir.join("ledger.db"),
        SecretString::new("cli-1f-hmac-key"),
        Box::new(FileAuditAnchor::new(dir.join("audit.anchor"))),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: account.into(),
            label: "CLI 1F".into(),
            color_hex: "#2563EB".into(),
            mode_default: TradingMode::Paper,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(account, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    paper.register_instrument(Exchange::NSE, "INFY", 408065, false, Decimal::new(5, 2));
    hub.ingest_tick(
        MarketTick {
            instrument_token: 408065,
            mode: TickMode::Quote,
            tradable: true,
            last_price: Price::from_str_exact("1500.00").unwrap(),
            last_traded_qty: Some(10),
            average_traded_price: None,
            volume_traded: Some(50_000),
            total_buy_qty: None,
            total_sell_qty: None,
            open: None,
            high: None,
            low: None,
            close: None,
            oi: None,
            oi_day_high: None,
            oi_day_low: None,
            last_trade_time_utc: None,
            exchange_timestamp_utc: None,
            depth_buy: vec![om_broker::QuoteDepthLevel {
                quantity: 120,
                price: Price::from_str_exact("1499.95").unwrap(),
                orders: 3,
            }],
            depth_sell: vec![om_broker::QuoteDepthLevel {
                quantity: 85,
                price: Price::from_str_exact("1500.05").unwrap(),
                orders: 2,
            }],
            received_utc: now,
        },
        Instant::now(),
    );

    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            device_authenticator: Arc::new(om_core::DemoDeviceAuthenticator),
            ..AccountActorConfig::paper_default(account, test_config())
        },
        ledger,
        paper as Arc<dyn om_broker::BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .unwrap();
    let mut router = CoreRouter::new(Arc::clone(&hub), None);
    router.register_actor(guard.handle());
    let router = Arc::new(router);
    let rt_handle = tokio::runtime::Handle::current();

    let call = |args: Vec<String>| {
        let router_c = Arc::clone(&router);
        let rt_c = rt_handle.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_tt_via_router(&rt_c, &router_c, account, &refs)
            })
            .await
            .unwrap()
        }
    };

    // 1) Human-readable formatting (without --json) renders compact tables & banners.
    // A warning on stderr would mean the daemon's reply no longer fits the CLI's view of it.
    let (code, out, err) = call(vec!["doctor".into()]).await;
    assert_eq!(code, exit_codes::OK);
    assert!(out.contains("OM Doctor"), "{out}");
    assert_eq!(err, "");

    let (code, out, _) = call(vec!["quote".into(), "NSE:INFY".into(), "--depth".into()]).await;
    assert_eq!(code, exit_codes::OK);
    assert!(
        out.contains("NSE:INFY")
            && out.contains("LTP=1500.00")
            && out.contains("1499.95")
            && out.contains("1500.05"),
        "expected LTP and 5-level depth ladder in human output: {out}"
    );

    let (code, out, err) = call(vec!["positions".into()]).await;
    assert_eq!(code, exit_codes::OK);
    assert!(out.contains("Positions") && out.contains("flat"), "{out}");
    assert_eq!(err, "");

    // 2) `tt risk lock` blocks confirmed orders (exit 3); `tt risk unlock --confirm` restores them.
    let (code, out, _) = call(vec![
        "risk".into(),
        "lock".into(),
        "--note".into(),
        "away".into(),
        "--json".into(),
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "{out}");

    let (code, out, _) = call(vec![
        "order".into(),
        "buy".into(),
        "NSE:INFY".into(),
        "--qty".into(),
        "5".into(),
        "--type".into(),
        "LIMIT".into(),
        "--price".into(),
        "1500.00".into(),
        "--confirm".into(),
        "--json".into(),
    ])
    .await;
    assert_eq!(code, exit_codes::BLOCKED, "{out}");

    let (code, out, _) = call(vec![
        "risk".into(),
        "unlock".into(),
        "--note".into(),
        "back".into(),
        "--confirm".into(),
        "--json".into(),
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "{out}");

    let (code, out, _) = call(vec!["risk".into(), "status".into()]).await;
    assert_eq!(code, exit_codes::OK);
    assert!(
        out.contains("Risk Status") && out.contains("locked=false"),
        "{out}"
    );

    // 3) `tt backup create` & `tt backup verify` round-trip over IPC (`SEC-3`).
    let backup_path = dir.join("cli.ombackup").display().to_string();
    let (code, out, _) = call(vec![
        "backup".into(),
        "create".into(),
        "--out".into(),
        backup_path.clone(),
        "--json".into(),
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "{out}");

    let (code, out, _) = call(vec![
        "backup".into(),
        "verify".into(),
        "--in".into(),
        backup_path,
        "--json".into(),
    ])
    .await;
    assert_eq!(code, exit_codes::OK, "{out}");
    let ver: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ver["data"]["has_anchor"], true);

    // 4) `tt session login` fails cleanly with exit 2 when no Kite session controller is configured.
    let (code, _, _) = call(vec!["session".into(), "login".into(), "--json".into()]).await;
    assert_eq!(code, exit_codes::INVALID_INPUT);

    guard.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn positions_human_output_warns_instead_of_claiming_flat_when_unsupported_rows_exist() {
    let cli = Cli::try_parse_from(["tt", "--account", "A", "positions"]).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = execute_cli_with_typed_sender(cli, &mut stdout, &mut stderr, |_| {
        Ok(om_ipc::IpcResponse::ok(
            "req-pos",
            serde_json::json!({
                "account_id": "A",
                "mode": "Paper",
                "net": [],
                "day": [],
                "unsupported_count": 2
            }),
        ))
    });
    assert_eq!(code, exit_codes::OK);
    let rendered = String::from_utf8(stdout).unwrap();
    assert!(
        rendered.contains("WARNING") && rendered.contains("INCOMPLETE") && rendered.contains("2"),
        "must warn about unsupported rows: {rendered}"
    );
    assert!(
        !rendered.contains("flat — no open positions"),
        "must NEVER claim account is flat when unsupported_count > 0: {rendered}"
    );
}

#[test]
fn positions_table_lines_up_under_its_headings() {
    let cli = Cli::try_parse_from(["tt", "--account", "A", "positions"]).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    execute_cli_with_typed_sender(cli, &mut stdout, &mut stderr, |_| {
        Ok(om_ipc::IpcResponse::ok(
            "req-pos",
            serde_json::json!({
                "account_id": "A",
                "mode": "Paper",
                "net": [{
                    "exchange": "NSE",
                    "tradingsymbol": "INFY",
                    "instrument_token": 408065,
                    "product": "MIS",
                    "quantity": -7,
                    "overnight_quantity": 0,
                    "average_price": "1500.05",
                    "last_price": "1499.50",
                    "realised_pnl": "0.00",
                    "unrealised_pnl": "3.85",
                    "total_pnl": "3.85"
                }],
                "day": [],
                "unsupported_count": 0
            }),
        ))
    });
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        "Positions · A [Paper] (1 net)\n\
         INSTRUMENT         PROD      QTY        AVG        LTP          PNL\n\
         NSE:INFY           MIS        -7    1500.05    1499.50         3.85\n"
    );
    assert!(stderr.is_empty());
}

#[test]
fn positions_reply_with_a_missing_quantity_prints_json_and_a_warning() {
    let cli = Cli::try_parse_from(["tt", "--account", "A", "positions"]).unwrap();
    let payload = serde_json::json!({
        "account_id": "A",
        "mode": "Paper",
        "net": [{
            "exchange": "NSE",
            "tradingsymbol": "INFY",
            "instrument_token": 408065,
            "product": "CNC",
            "overnight_quantity": 0,
            "average_price": "1500.00",
            "last_price": "1505.00",
            "realised_pnl": "0.00",
            "unrealised_pnl": "25.00",
            "total_pnl": "25.00"
        }],
        "unsupported_count": 0
    });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = execute_cli_with_typed_sender(cli, &mut stdout, &mut stderr, |_| {
        Ok(om_ipc::IpcResponse::ok("req-pos", payload.clone()))
    });
    assert_eq!(code, exit_codes::OK);
    let rendered = String::from_utf8(stdout).unwrap();
    let err = String::from_utf8(stderr).unwrap();
    let json = serde_json::to_string_pretty(&payload).unwrap();
    assert_eq!(
        rendered,
        format!("{json}\n"),
        "a reply that does not match the positions view must print its JSON"
    );
    assert!(
        err.contains("warning: reply did not match the positions view"),
        "mismatch must warn on stderr: {err}"
    );
    assert!(
        !rendered.contains("Positions ·"),
        "must not render a positions table from a reply that is missing quantity: {rendered}"
    );
}

#[test]
fn positions_reply_without_data_prints_json_null_and_a_warning() {
    let run = |data: Option<serde_json::Value>| {
        let cli = Cli::try_parse_from(["tt", "--account", "A", "positions"]).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = execute_cli_with_typed_sender(cli, &mut stdout, &mut stderr, |_| {
            Ok(om_ipc::IpcResponse {
                schema_version: om_ipc::IPC_SCHEMA_VERSION,
                id: "req-empty".into(),
                ok: true,
                exit_code: exit_codes::OK,
                data,
                error: None,
            })
        });
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };

    for data in [None, Some(serde_json::Value::Null)] {
        let (code, rendered, err) = run(data);
        assert_eq!(code, exit_codes::OK);
        assert_eq!(rendered, "null\n", "missing data must print JSON null");
        assert!(
            err.contains("warning: reply did not match the positions view"),
            "missing data must warn: {err}"
        );
    }
}

#[test]
fn doctor_reply_without_prior_day_orders_prints_json_and_a_warning() {
    let cli = Cli::try_parse_from(["tt", "--account", "A", "doctor"]).unwrap();
    let payload = serde_json::json!({
        "account_id": "A",
        "mode": "Paper",
        "is_halted": false,
        "trading_lock": { "is_locked": false },
        "premarket": { "verdict": "Ready" },
        "audit_chain": { "ok": true },
        "instruments_loaded": 1,
        "stale_token_count": 0
    });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = execute_cli_with_typed_sender(cli, &mut stdout, &mut stderr, |_| {
        Ok(om_ipc::IpcResponse::ok("req-doc", payload.clone()))
    });
    assert_eq!(code, exit_codes::OK);
    let rendered = String::from_utf8(stdout).unwrap();
    let err = String::from_utf8(stderr).unwrap();
    let json = serde_json::to_string_pretty(&payload).unwrap();
    assert_eq!(rendered, format!("{json}\n"));
    assert!(
        err.contains("warning: reply did not match the doctor view"),
        "a doctor reply missing prior-day orders must warn: {err}"
    );
    assert!(
        !rendered.contains("OM Doctor"),
        "must not render the doctor banner: {rendered}"
    );
}

#[test]
fn backup_create_resolves_relative_output_path_to_absolute_before_ipc() {
    let cli = Cli::try_parse_from([
        "tt",
        "--account",
        "A",
        "backup",
        "create",
        "--out",
        "rel.ombackup",
    ])
    .unwrap();
    let mut seen_path = None;
    let code = execute_cli_with_typed_sender(cli, &mut Vec::new(), &mut Vec::new(), |req| {
        if let om_ipc::IpcCommand::BackupCreate { ref out_path, .. } = req.command {
            seen_path = Some(out_path.clone());
        }
        Ok(om_ipc::IpcResponse::ok(
            "req-bkp",
            serde_json::json!({"ok": true}),
        ))
    });
    assert_eq!(code, exit_codes::OK);
    let p = seen_path.expect("BackupCreate command captured");
    assert!(
        std::path::Path::new(&p).is_absolute() && p.ends_with("rel.ombackup"),
        "relative backup path must be resolved to absolute on client side: {p}"
    );
}

#[test]
fn a_lost_answer_is_exit_7_for_anything_that_may_have_changed_an_order() {
    let run = |args: &[&str], error: IpcTransportError| {
        let argv = ["tt", "--account", "A"].iter().chain(args);
        let cli = Cli::try_parse_from(argv).unwrap();
        execute_cli_with_typed_sender(cli, &mut Vec::new(), &mut Vec::new(), |_| Err(error))
    };
    let lost = || IpcTransportError::AmbiguousAfterSend("timeout".into());
    let garbled = || IpcTransportError::MalformedResponse("not JSON".into());
    let order = [
        "order", "buy", "NSE:INFY", "--qty", "5", "--type", "LIMIT", "--price", "1500",
    ];
    let confirmed: Vec<&str> = order.iter().copied().chain(["--confirm"]).collect();

    for error in [lost, garbled] {
        assert_eq!(run(&confirmed, error()), exit_codes::UNKNOWN_ORDER);
        assert_eq!(run(&["risk", "halt"], error()), exit_codes::UNKNOWN_ORDER);
        let flatten = ["risk", "flatten", "--confirm"];
        assert_eq!(run(&flatten, error()), exit_codes::UNKNOWN_ORDER);
        assert_eq!(run(&order, error()), exit_codes::INFRA_ERROR);
        assert_eq!(run(&["positions"], error()), exit_codes::INFRA_ERROR);
    }
    let unsent = IpcTransportError::BeforeSend("no socket".into());
    assert_eq!(run(&confirmed, unsent), exit_codes::INFRA_ERROR);
}

/// A shell that already points at the real daemon must not turn a demo command into a real one.
#[test]
fn a_demo_command_never_leaves_the_demo() {
    let home = std::env::temp_dir().join(format!("tt-demo-{}", uuid::Uuid::new_v4()));
    let real = home.join(".om/core.sock");
    let tt = || {
        let mut tt = std::process::Command::new(env!("CARGO_BIN_EXE_tt"));
        tt.env_clear().env("HOME", &home).env("OM_DEMO", "1");
        tt
    };
    let inherited = tt()
        .env("OM_SOCKET", &real)
        .args(["risk", "flatten", "--confirm"])
        .output()
        .unwrap();
    let explicit = tt()
        .args(["risk", "flatten", "--confirm", "--socket"])
        .arg(&real)
        .output()
        .unwrap();
    for refused in [inherited, explicit] {
        let message = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(6), "{message}");
        assert!(
            message.contains("OM_DEMO uses only the socket"),
            "{message}"
        );
    }
}
