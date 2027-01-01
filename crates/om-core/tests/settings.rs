//! Every value in `config/defaults.toml` must change what the service does.

#[allow(dead_code)]
mod support;

use chrono::{DateTime, Duration, Utc};
use om_core::AccountActorConfig;
use om_domain::{
    Exchange, OmConfig, Order, OrderEvent, OrderRole, OrderSource, OrderType, Product, Side,
    Validity,
};
use om_risk::PaperFault;
use om_storage::Ledger;
use std::path::Path;
use support::{ledger, price, Rig, ACCOUNT, INFY, PAPER};

const DEFAULTS: &str = include_str!("../../../config/defaults.toml");

fn infy_buy(created_utc: DateTime<Utc>) -> Order {
    Order::new_draft(
        ACCOUNT,
        PAPER,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        INFY,
        Side::Buy,
        Product::MIS,
        OrderType::Limit,
        Validity::Day,
        10,
        Some(price("1490")),
        None,
        None,
        None,
        None,
        created_utc,
    )
    .unwrap()
}

fn rejected() -> OrderEvent {
    OrderEvent::BrokerSyncRejected {
        plain_reason: "no".into(),
        raw_reason: "no".into(),
    }
}

/// Saves an INFY buy of 10 created and sent at `at`, then moved through `last`.
fn save_submitted(ledger: &mut Ledger, at: DateTime<Utc>, last: OrderEvent) {
    save_sent(ledger, at, at, last);
}

fn save_sent(
    ledger: &mut Ledger,
    created_utc: DateTime<Utc>,
    sent_utc: DateTime<Utc>,
    last: OrderEvent,
) {
    let mut order = infy_buy(created_utc);
    let mut from = None;
    for event in [
        None,
        Some(OrderEvent::BeginRiskCheck),
        Some(OrderEvent::RiskPassedAndDequeued),
        Some(last),
    ] {
        if let Some(event) = event {
            order.apply(event, sent_utc).unwrap();
        }
        ledger
            .save_order_transition(&mut order, from, "fixture", "{}", sent_utc)
            .unwrap();
        from = Some(order.state);
    }
}

#[tokio::test]
async fn the_configured_number_of_rejections_halts_trading() {
    let rig = Rig::start_configured(
        ledger(),
        |c| c.risk.consecutive_reject_halt_threshold = 2,
        |_| {},
    );
    for expected_halt in [false, true] {
        rig.broker.paper.inject_place_fault(PaperFault::Reject {
            plain_reason: "no".into(),
            raw_reason: "no".into(),
        });
        rig.place(|_| {}).await;
        assert_eq!(rig.risk_status().await["is_halted"], expected_halt);
    }
}

#[tokio::test]
async fn the_configured_wait_decides_when_an_unknown_order_is_escalated() {
    for (limit, escalated) in [(30, 1), (120, 0)] {
        let mut ledger = ledger();
        save_submitted(
            &mut ledger,
            Utc::now() - Duration::seconds(60),
            OrderEvent::SubmissionAmbiguous,
        );
        let rig = Rig::start_configured(ledger, |c| c.risk.unknown_escalation_secs = limit, |_| {});
        let held = rig.risk_status().await["held_unknown_symbols"].clone();
        assert_eq!(
            held.as_array().map(Vec::len),
            Some(escalated),
            "limit {limit}: {held}"
        );
    }
}

#[tokio::test]
async fn the_configured_window_decides_what_counts_as_a_duplicate() {
    for (window, accepted) in [(3, true), (120, false)] {
        let mut ledger = ledger();
        save_submitted(
            &mut ledger,
            Utc::now() - Duration::seconds(60),
            OrderEvent::BrokerSyncRejected {
                plain_reason: "no".into(),
                raw_reason: "no".into(),
            },
        );
        let rig = Rig::start_configured(
            ledger,
            |c| c.risk.duplicate_order_window_secs = window,
            |_| {},
        );
        let reply = rig
            .place(|p| {
                p.confirm_warnings = false;
                p.override_note = None;
            })
            .await;
        assert_eq!(reply.ok, accepted, "window {window}: {reply:?}");
    }
}

/// Places 10 INFY without accepting any warning.
async fn accepted_without_warnings(rig: &Rig) -> bool {
    rig.place(|p| {
        p.confirm_warnings = false;
        p.override_note = None;
    })
    .await
    .ok
}

/// `RSK-7` counts from the moment an order was sent, not from when its draft was written.
#[tokio::test]
async fn an_old_draft_sent_just_now_is_still_a_duplicate() {
    for waited_as_draft in [0, 30, 3_600] {
        let mut ledger = ledger();
        let now = Utc::now();
        save_sent(
            &mut ledger,
            now - Duration::seconds(waited_as_draft),
            now,
            rejected(),
        );
        let rig =
            Rig::start_configured(ledger, |c| c.risk.duplicate_order_window_secs = 10, |_| {});
        assert!(
            !accepted_without_warnings(&rig).await,
            "draft waited {waited_as_draft} s"
        );
    }
}

/// Orders that were never sent must not hide one that was.
#[tokio::test]
async fn many_unsent_orders_do_not_hide_a_recent_submission() {
    let mut ledger = ledger();
    let now = Utc::now();
    save_sent(&mut ledger, now, now, rejected());
    for n in 0..300 {
        let mut order = infy_buy(now + Duration::milliseconds(n));
        ledger
            .save_order_transition(&mut order, None, "fixture", "{}", now)
            .unwrap();
        if n % 2 == 0 {
            let from = Some(order.state);
            order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
            order
                .apply(
                    OrderEvent::RiskBlocked {
                        reason: "fixture".into(),
                    },
                    now,
                )
                .unwrap();
            ledger
                .save_order_transition(&mut order, from, "fixture", "{}", now)
                .unwrap();
        }
    }
    let rig = Rig::start_configured(ledger, |c| c.risk.duplicate_order_window_secs = 10, |_| {});
    assert!(!accepted_without_warnings(&rig).await);
}

/// The largest values the settings allow must not stop the account's thread.
#[tokio::test]
async fn the_largest_allowed_times_work() {
    let mut ledger = ledger();
    let sent = Utc::now() - Duration::seconds(60);
    save_submitted(&mut ledger, sent, OrderEvent::SubmissionAmbiguous);
    let rig = Rig::start_configured(
        ledger,
        |c| {
            let most = om_domain::MAX_TIMER_SECS;
            c.risk.unknown_escalation_secs = most;
            c.risk.duplicate_order_window_secs = most;
            c.risk.queue_ttl_secs = most;
            c.risk.stale_price_threshold_secs = most;
            c.risk.max_margin_snapshot_age_secs = most;
            c.operations.reconcile_open_orders_interval_secs = most;
            c.operations.idle_lock_timeout_secs = most;
            c.validate().unwrap();
        },
        |_| {},
    );
    assert!(rig.place(|_| {}).await.ok);
    rig.reconcile().await;
}

#[test]
fn the_configured_interval_is_used_for_reconciliation() {
    let mut config = OmConfig::from_toml_str(DEFAULTS).unwrap();
    config.operations.reconcile_open_orders_interval_secs = 7;
    let actor = AccountActorConfig::paper_default(ACCOUNT, config);
    assert_eq!(actor.periodic_reconcile_secs, 7);
}

/// A setting nobody reads is worse than a missing one: the operator believes it works.
#[test]
fn every_setting_is_read_somewhere() {
    // Zerodha's own ceilings. `OmConfig::validate` refuses OM limits above them.
    const CHECKED_AT_LOAD: [&str; 2] = ["max_orders_per_sec", "max_orders_per_day"];

    fn collect(dir: &Path, out: &mut String) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() && name != "tests" {
                collect(&path, out);
            } else if name.ends_with(".rs") && name != "config.rs" && name != "tests.rs" {
                out.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut source = String::new();
    for krate in std::fs::read_dir(crates).unwrap() {
        let src = krate.unwrap().path().join("src");
        if src.is_dir() {
            collect(&src, &mut source);
        }
    }
    let keys: Vec<_> = DEFAULTS
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('=').map(|(key, _)| key.trim()))
        .collect();
    assert!(keys.len() > 20, "found only {keys:?}");
    let unread: Vec<_> = keys
        .into_iter()
        .filter(|key| !CHECKED_AT_LOAD.contains(key) && !source.contains(&format!(".{key}")))
        .collect();
    assert!(unread.is_empty(), "settings with no effect: {unread:?}");
}

#[test]
fn a_demo_daemon_refuses_another_daemons_socket() {
    let home = std::env::temp_dir().join(format!("om-demo-{}", uuid::Uuid::new_v4()));
    let refused = std::process::Command::new(env!("CARGO_BIN_EXE_om-core"))
        .env_clear()
        .env("HOME", &home)
        .env("OM_DEMO", "1")
        .env("OM_SOCKET", home.join(".om/core.sock"))
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    assert!(
        message.contains("OM_DEMO uses only the socket"),
        "{message}"
    );
    assert!(!home.exists(), "nothing may be created");
}
