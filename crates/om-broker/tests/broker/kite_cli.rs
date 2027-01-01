use super::*;

#[test]
fn cli_dry_run_act12_ledger_record_and_subprocess_timeout() {
    let now = fixed_now();

    // CLI modify/cancel preview returns dry_run=true (distinct from real execution)
    let cli_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true,"method":"PUT","path":"/orders/regular/261231000100"}"#
                .into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true,"method":"DELETE","path":"/orders/regular/261231000100"}"#
                .into(),
            stderr: String::new(),
        }),
    ]);
    let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &cli_runner);
    let mut mod_req = sample_modify_req(OrderType::Limit, None);
    mod_req.confirm = false;
    let mod_ack = cli.modify_order(&mod_req).unwrap();
    assert!(mod_ack.dry_run);
    let mut can_req = sample_cancel_req();
    can_req.confirm = false;
    let can_ack = cli.cancel_order(&can_req).unwrap();
    assert!(can_ack.dry_run);

    // ACT-12 block records a BLOCK row in SQLite risk_decisions + HMAC audit_log!
    let mut ledger = Ledger::open_in_memory(
        SecretString::new("audit-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger
        .upsert_account(&AccountRecord {
            account_id: "test-account".into(),
            label: "Primary".into(),
            color_hex: "#38bdf8".into(),
            mode_default: TradingMode::Live,
            bod_capital: Money::from_str_exact("500000").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();
    let mut draft = Order::new_draft(
        "test-account",
        TradingMode::Live,
        OrderSource::Strategy {
            strategy_id: "orb".into(),
            version: "1.0".into(),
            signal: "s1".into(),
        },
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        10,
        Some(Price::from_str_exact("1500").unwrap()),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut draft, None, "Draft", "{}", now)
        .unwrap();

    let shared_ledger = Mutex::new(ledger);
    let recorder = LedgerPolicyBlockRecorder::new(&shared_ledger);
    let empty_runner = QueuedCli::new(vec![]);
    let cli_audited = KiteCliAdapter::new("test-account", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&recorder)
        .with_clock(fixed_now);

    let mut strat_req = sample_place_req(OrderType::Limit, None);
    strat_req.internal_id = draft.internal_id;
    strat_req.source = draft.source.clone();
    assert!(matches!(
        cli_audited.place_order(&strat_req),
        Err(BrokerError::AutomatedOrderBlockedOnKiteCli { .. })
    ));
    assert_eq!(empty_runner.call_count(), 0);
    {
        let mut guard = shared_ledger.lock().unwrap();
        let (result, rules): (String, String) = guard
            .connection()
            .query_row(
                "SELECT result, rules_json FROM risk_decisions WHERE internal_id = ?1",
                [draft.internal_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(result, "BLOCK");
        assert!(rules.contains("ACT-12"));
        assert!(guard.verify_audit_chain().is_ok());
    }

    // SystemCommandRunner enforces timeout on a hung process!
    let fast_timeout = SystemCommandRunner::with_timeout(StdDuration::from_millis(100));
    let err = fast_timeout
        .run("/bin/sleep", &["5".to_string()])
        .unwrap_err();
    assert!(err.contains("timed out"), "got: {err}");
}

#[test]
fn act12_without_order_grandchild_timeout_and_cli_modify_validity() {
    // 1) ACT-12 block on cancel (internal_id=None) AND place with unknown internal_id
    // MUST still persist POLICY_BLOCK rows into audit_log (no orders FK required)!
    let ledger = Ledger::open_in_memory(
        SecretString::new("audit-key"),
        Some(Box::new(InMemoryAuditAnchor::default())),
    )
    .unwrap();
    let shared_ledger = Mutex::new(ledger);
    let recorder = LedgerPolicyBlockRecorder::new(&shared_ledger);
    let empty_runner = QueuedCli::new(vec![]);
    let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&recorder)
        .with_clock(fixed_now);

    let err1 = cli
        .cancel_order(&CancelOrderRequest {
            internal_id: None,
            broker_order_id: "261231000001".into(),
            source: OrderSource::Schedule {
                schedule_id: "sched-9".into(),
            },
            confirm: true,
        })
        .unwrap_err();
    assert!(matches!(
        err1,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: None,
            ..
        }
    ));

    let mut unknown_order_req = sample_place_req(OrderType::Limit, None);
    unknown_order_req.source = OrderSource::AlertRule {
        alert_id: "alt-9".into(),
    };
    let err2 = cli.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err2,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: None,
            ..
        }
    ));

    {
        let mut guard = shared_ledger.lock().unwrap();
        let count: i64 = guard
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM audit_log WHERE event_type = 'POLICY_BLOCK'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert!(guard.verify_audit_chain().is_ok());
    }

    // Failing PolicyBlockRecorder surfaces its error via audit_error: Some(...)!
    struct FailingRecorder;
    impl PolicyBlockRecorder for FailingRecorder {
        fn record_act12_block(
            &self,
            _internal_id: Option<Uuid>,
            _order_source: &OrderSource,
            _action: &str,
            _now_utc: DateTime<Utc>,
        ) -> Result<(), String> {
            Err("audit disk full".into())
        }
    }
    let cli_fail_rec = KiteCliAdapter::new("test-account", TradingMode::Live, &empty_runner)
        .with_policy_recorder(&FailingRecorder)
        .with_clock(fixed_now);
    let err3 = cli_fail_rec.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err3,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: Some(ref e),
            ..
        } if e.contains("audit disk full")
    ));

    // Missing PolicyBlockRecorder also surfaces audit_error: Some(...) so unwired auditing is never silent!
    let cli_no_rec = KiteCliAdapter::new("test-account", TradingMode::Live, &empty_runner);
    let err4 = cli_no_rec.place_order(&unknown_order_req).unwrap_err();
    assert!(matches!(
        err4,
        BrokerError::AutomatedOrderBlockedOnKiteCli {
            audit_error: Some(ref e),
            ..
        } if e.contains("no PolicyBlockRecorder")
    ));

    // Contradictory dry_run=true when confirm=true MUST fail safely as AmbiguousNetwork!
    let bad_dry_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"dry_run":true}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_bad_dry = KiteCliAdapter::new("test-account", TradingMode::Live, &bad_dry_runner)
        .with_expected_user_id("AB1234");
    assert!(matches!(
        cli_bad_dry.place_order(&sample_place_req(OrderType::Limit, None)),
        Err(BrokerError::AmbiguousNetwork(_))
    ));

    // 2) CLI modify_order forwards `--order-id <ID>` and `--validity IOC`!
    let mod_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"order_id":"261231000100"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_mod = KiteCliAdapter::new("test-account", TradingMode::Live, &mod_runner)
        .with_expected_user_id("AB1234");
    let mut ioc_mod = sample_modify_req(OrderType::Limit, None);
    ioc_mod.validity = Validity::Ioc;
    cli_mod.modify_order(&ioc_mod).unwrap();
    let sent_args = mod_runner.calls.lock().unwrap()[1].clone();
    let id_idx = sent_args
        .iter()
        .position(|a| a == "--order-id")
        .expect("--order-id flag must be passed on modify_order");
    assert_eq!(sent_args[id_idx + 1], "261231000100");
    let val_idx = sent_args
        .iter()
        .position(|a| a == "--validity")
        .expect("--validity flag must be passed on modify_order");
    assert_eq!(sent_args[val_idx + 1], "IOC");

    // 3) Grandchild holding stdout pipe is killed with its process group promptly!
    let start = std::time::Instant::now();
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_millis(250));
    let timeout_err = runner
        .run("/bin/sh", &["-c".into(), "sleep 6 & wait".into()])
        .unwrap_err();
    let elapsed = start.elapsed();
    assert!(timeout_err.contains("timed out"), "got: {timeout_err}");
    assert!(
        elapsed < StdDuration::from_secs(2),
        "grandchild held pipe open too long: {elapsed:?}"
    );
}

#[test]
fn cli_stdin_null_and_oauth_state_binding() {
    // 1) SystemCommandRunner uses Stdio::null() so a command waiting on stdin exits immediately!
    let start = std::time::Instant::now();
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_secs(5));
    let out = runner
        .run("/bin/sh", &["-c".into(), "read line; echo done".into()])
        .unwrap();
    assert!(
        start.elapsed() < StdDuration::from_secs(1),
        "stdin prompt should hit EOF immediately, took {:?}",
        start.elapsed()
    );
    assert_eq!(out.stdout.trim(), "done");

    // 2) OAuth login URL carries `redirect_params=state%3D...` and callback validates state!
    let store = InMemorySecretStore::default();
    let mgr = KiteSessionManager::new("test-account", TradingMode::Paper, "06:00", &store).unwrap();
    mgr.store_app_credentials(&SecretString::new("api_k"), &SecretString::new("api_s"))
        .unwrap();
    let state = generate_oauth_state();
    assert!(state.len() >= 16);
    let login_url = mgr.build_login_url_with_state(&state).unwrap();
    assert!(login_url.contains(&format!("redirect_params=state%3D{state}")));

    assert_eq!(
        parse_oauth_callback_target_with_state(
            &format!("/callback?request_token=tok9&status=success&state={state}"),
            Some(&state)
        )
        .unwrap(),
        "tok9"
    );
    assert!(parse_oauth_callback_target_with_state(
        "/callback?request_token=tok9&status=success&state=wrong_state",
        Some(&state)
    )
    .is_err());
    assert!(parse_oauth_callback_target_with_state(
        "/callback?request_token=tok9&status=success",
        Some(&state)
    )
    .is_err());
}

#[test]
#[ignore = "needs the `kite` program: cargo test -p om-broker -- --ignored kite_cli_contract"]
fn kite_cli_contract_against_installed_binary_place_modify_cancel() {
    // Dry runs (confirm=false) against the real program, with a config path that does not exist:
    // no credentials, no network, no writes.
    let version = std::process::Command::new("kite")
        .arg("--version")
        .output()
        .expect("this test needs Zerodha's `kite` program on PATH");
    assert!(
        version.status.success(),
        "`kite --version` failed: {version:?}"
    );
    let version_out = String::from_utf8_lossy(&version.stdout).trim().to_string();
    eprintln!("Running Kite CLI contract test against installed `{version_out}`");

    let unique_cfg = std::env::temp_dir().join(format!("om_kite_contract_{}.json", Uuid::now_v7()));
    let runner = SystemCommandRunner::with_timeout(StdDuration::from_secs(5));
    let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &runner)
        .with_config_path(unique_cfg.to_string_lossy().into_owned());

    let mut place_req = sample_place_req(OrderType::Limit, None);
    place_req.confirm = false;
    let place_ack = cli.place_order(&place_req).unwrap();
    assert!(place_ack.dry_run);

    let mut slm_place_req =
        sample_place_req(OrderType::StopLossMarket, Some(MarketProtection::Auto));
    slm_place_req.confirm = false;
    slm_place_req.validity = Validity::TtlMinutes(5);
    assert!(cli.place_order(&slm_place_req).unwrap().dry_run);

    let mut modify_req = sample_modify_req(OrderType::Limit, None);
    modify_req.confirm = false;
    modify_req.validity = Validity::Ioc;
    let modify_ack = cli.modify_order(&modify_req).unwrap();
    assert!(modify_ack.dry_run);
    assert_eq!(modify_ack.broker_order_id, "261231000100");

    let mut slm_modify_req =
        sample_modify_req(OrderType::StopLossMarket, Some(MarketProtection::Auto));
    slm_modify_req.confirm = false;
    assert!(cli.modify_order(&slm_modify_req).unwrap().dry_run);

    let mut cancel_req = sample_cancel_req();
    cancel_req.confirm = false;
    let cancel_ack = cli.cancel_order(&cancel_req).unwrap();
    assert!(cancel_ack.dry_run);
    assert_eq!(cancel_ack.broker_order_id, "261231000100");
}

#[test]
fn cli_account_identity_blocks_missing_unpinned_or_mismatched_user() {
    // 1) session_info() populates user_id from `kite --json user profile` and flags mismatches!
    let ok_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_ok = KiteCliAdapter::new("test-account", TradingMode::Live, &ok_runner)
        .with_expected_user_id("AB1234");
    let info = cli_ok.session_info(fixed_now());
    assert_eq!(info.state, SessionState::SignedIn);
    assert_eq!(info.user_id.as_deref(), Some("AB1234"));

    // Mismatched profile in session_info() reports Unauthenticated!
    let mismatch_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"OTHER99"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_mismatch = KiteCliAdapter::new("test-account", TradingMode::Live, &mismatch_runner)
        .with_expected_user_id("AB1234");
    assert_eq!(
        cli_mismatch.session_info(fixed_now()).state,
        SessionState::Unauthenticated
    );

    // Unpinned Paper-mode CLI adapter MUST ALSO report Unauthenticated in session_info(),
    // consistent with account reads requiring a pinned expected_user_id!
    let unpinned_paper_runner = QueuedCli::new(vec![
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"ok":true}"#.into(),
            stderr: String::new(),
        }),
        Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"AB1234"}"#.into(),
            stderr: String::new(),
        }),
    ]);
    let cli_unpinned_paper =
        KiteCliAdapter::new("test-account", TradingMode::Paper, &unpinned_paper_runner);
    assert_eq!(
        cli_unpinned_paper.session_info(fixed_now()).state,
        SessionState::Unauthenticated
    );

    // 2) Live mutations without expected_user_id pinned are refused with ZERO CLI calls!
    let unpinned_runner = QueuedCli::new(vec![]);
    let cli_unpinned = KiteCliAdapter::new("test-account", TradingMode::Live, &unpinned_runner);
    assert!(matches!(
        cli_unpinned.place_order(&sample_place_req(OrderType::Limit, None)),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.modify_order(&sample_modify_req(OrderType::Limit, None)),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.cancel_order(&sample_cancel_req()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(unpinned_runner.call_count(), 0);

    // 3) Live mutations when `user profile` returns wrong user OR missing user_id NEVER run order command!
    for bad_profile in [r#"{"user_id":"OTHER99"}"#, r#"{}"#] {
        for op in ["place", "modify", "cancel"] {
            let runner = QueuedCli::new(vec![Ok(CommandOutput {
                exit_code: 0,
                stdout: bad_profile.into(),
                stderr: String::new(),
            })]);
            let cli = KiteCliAdapter::new("test-account", TradingMode::Live, &runner)
                .with_expected_user_id("AB1234");
            let res = match op {
                "place" => cli
                    .place_order(&sample_place_req(OrderType::Limit, None))
                    .map(|_| ()),
                "modify" => cli
                    .modify_order(&sample_modify_req(OrderType::Limit, None))
                    .map(|_| ()),
                "cancel" => cli.cancel_order(&sample_cancel_req()).map(|_| ()),
                _ => unreachable!(),
            };
            assert!(
                matches!(res, Err(BrokerError::SessionExpired(_))),
                "bad_profile={bad_profile} op={op} must fail SessionExpired, got {res:?}"
            );
            // Only the 1 `user profile` check ran; the order command NEVER ran!
            assert_eq!(runner.call_count(), 1);
            assert_eq!(
                runner.calls.lock().unwrap()[0],
                vec!["--json", "user", "profile"]
            );
        }
    }
}

#[test]
fn cli_account_scoped_reads_verify_identity_while_market_quotes_stay_lightweight() {
    // 1) Unpinned adapter refuses all 5 account-scoped reads with ZERO CLI calls!
    let unpinned_runner = QueuedCli::new(vec![]);
    let cli_unpinned = KiteCliAdapter::new("test-account", TradingMode::Paper, &unpinned_runner);
    assert!(matches!(
        cli_unpinned.fetch_margins(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_orders(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_trades(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_positions(fixed_now()),
        Err(BrokerError::SessionExpired(_))
    ));
    assert!(matches!(
        cli_unpinned.fetch_holdings(),
        Err(BrokerError::SessionExpired(_))
    ));
    assert_eq!(unpinned_runner.call_count(), 0);

    // 2) Mismatched authenticated profile refuses all 5 reads BEFORE invoking the data command!
    for op in ["margins", "orders", "trades", "positions", "holdings"] {
        let runner = QueuedCli::new(vec![Ok(CommandOutput {
            exit_code: 0,
            stdout: r#"{"user_id":"OTHER99"}"#.into(),
            stderr: String::new(),
        })]);
        let cli = KiteCliAdapter::new("test-account", TradingMode::Paper, &runner)
            .with_expected_user_id("AB1234");
        let res = match op {
            "margins" => cli.fetch_margins(fixed_now()).map(|_| ()),
            "orders" => cli.fetch_orders().map(|_| ()),
            "trades" => cli.fetch_trades().map(|_| ()),
            "positions" => cli.fetch_positions(fixed_now()).map(|_| ()),
            "holdings" => cli.fetch_holdings().map(|_| ()),
            _ => unreachable!(),
        };
        assert!(
            matches!(res, Err(BrokerError::SessionExpired(_))),
            "op={op} must reject mismatched profile"
        );
        assert_eq!(runner.call_count(), 1);
        assert_eq!(
            runner.calls.lock().unwrap()[0],
            vec!["--json", "user", "profile"]
        );
    }

    // 3) Market-data quotes (`fetch_quote_raw`) do NOT add an extra `user profile` call!
    let quote_runner = QueuedCli::new(vec![Ok(CommandOutput {
        exit_code: 0,
        stdout: r#"{"NSE:INFY":{"last_price":1500.0}}"#.into(),
        stderr: String::new(),
    })]);
    let cli_q = KiteCliAdapter::new("test-account", TradingMode::Paper, &quote_runner)
        .with_expected_user_id("AB1234");
    let q = cli_q.fetch_quote_raw("NSE:INFY").unwrap();
    assert_eq!(q["NSE:INFY"]["last_price"], 1500.0);
    assert_eq!(quote_runner.call_count(), 1);
    assert_eq!(
        quote_runner.calls.lock().unwrap()[0],
        vec!["--json", "market", "quote", "NSE:INFY"]
    );
}
