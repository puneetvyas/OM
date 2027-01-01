//! One dedicated thread per account and mode (`docs/EXECUTION-INVARIANTS.md`).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `mailbox` | Waiting commands; Halt first |
//! | `runtime` | The account's state and the work repeated on every tick |
//! | `commands` | Answering one command |
//! | `flatten` | Driving Flatten sessions |
//! | `broker_view` | Last known positions, holdings and margins |
//! | `snapshot` | State handed to the Risk Gate |
//! | `pnl` | P&L and the daily loss limit |
//! | `schedule` | When to reconcile and re-read positions |
//!
//! The thread knows its broker only as a `BrokerAdapter`; nothing here depends on which one it is.

mod broker_view;
mod commands;
mod flatten;
mod mailbox;
mod pnl;
mod runtime;
mod schedule;
mod snapshot;

use crate::history_sink::OffPathHistorySink;
use crate::ipc::{exit_codes, IpcCommand, IpcResponse};
use crate::market_data::MarketHub;
use crate::reconciler::ReconciliationReport;
use mailbox::{Envelope, Mailbox, Refused};
use om_broker::{BrokerAdapter, MarketCalendar, SntpMeasurement};
use om_domain::{OmConfig, Price, TradingMode};
use om_storage::Ledger;
use runtime::{run_account_thread, AccountParts};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use tokio::sync::oneshot;

/// Settings for one account's thread.
pub struct AccountActorConfig {
    pub account_id: String,
    pub mode: TradingMode,
    pub base_config: OmConfig,
    pub calendar: MarketCalendar,
    pub registered_static_ips: Vec<String>,
    pub observed_egress_ip: Option<String>,
    pub clock_measurement: Option<SntpMeasurement>,
    pub periodic_reconcile_secs: u64,
    pub consecutive_reject_halt_threshold: u32,
    /// Longest pause between background sweeps, 5 to 250 ms.
    pub tick_interval_ms: u64,
}

impl AccountActorConfig {
    pub fn paper_default(account_id: impl Into<String>, base_config: OmConfig) -> Self {
        Self {
            account_id: account_id.into(),
            mode: TradingMode::Paper,
            base_config,
            calendar: MarketCalendar::default(),
            registered_static_ips: Vec::new(),
            observed_egress_ip: None,
            clock_measurement: None,
            periodic_reconcile_secs: 60,
            consecutive_reject_halt_threshold: 5,
            tick_interval_ms: 50,
        }
    }
}

/// Sends commands to an account's thread. Cheap to clone.
#[derive(Clone)]
pub struct AccountActorHandle {
    account_id: String,
    mode: TradingMode,
    mailbox: Arc<Mailbox>,
}

/// Owns an account's thread. Dropping it stops the thread and waits for it to finish.
pub struct AccountActorGuard {
    handle: AccountActorHandle,
    thread: Option<JoinHandle<()>>,
}

impl AccountActorGuard {
    pub fn handle(&self) -> AccountActorHandle {
        self.handle.clone()
    }

    pub fn shutdown(self) {}
}

impl Drop for AccountActorGuard {
    fn drop(&mut self) {
        self.handle.mailbox.request_shutdown();
        if let Some(thread) = self.thread.take() {
            // A panic was already printed by the thread itself.
            let _ = thread.join();
        }
    }
}

impl AccountActorHandle {
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn mode(&self) -> TradingMode {
        self.mode
    }

    /// Sends one command and waits for the answer.
    pub async fn execute(&self, request_id: String, command: IpcCommand) -> IpcResponse {
        let may_change_orders = command.may_change_orders();
        let (reply, answer) = oneshot::channel();
        let posted = self.mailbox.post(Envelope {
            request_id: request_id.clone(),
            command,
            reply,
            received: Instant::now(),
        });
        let account = format!("account '{}' ({:?})", self.account_id, self.mode);
        if let Err(refused) = posted {
            let message = match refused {
                Refused::Full => format!("{account} has too many commands waiting"),
                Refused::Closed => format!("{account} is stopped"),
            };
            return IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_UNAVAILABLE",
                message,
                None,
            );
        }
        match answer.await {
            Ok(response) => response,
            Err(_) => IpcResponse::err(
                request_id,
                if may_change_orders {
                    exit_codes::UNKNOWN_ORDER
                } else {
                    exit_codes::INFRA_ERROR
                },
                "ACTOR_CLOSED",
                format!("{account} stopped before answering"),
                None,
            ),
        }
    }
}

/// Starts an account's thread and waits for its first reconciliation.
///
/// Commands are served only after that has succeeded, so no order is judged against a ledger that
/// has not been compared with the broker.
pub fn spawn_account_actor(
    cfg: AccountActorConfig,
    ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
) -> Result<(AccountActorGuard, ReconciliationReport), String> {
    let handle = AccountActorHandle {
        account_id: cfg.account_id.clone(),
        mode: cfg.mode,
        mailbox: Arc::new(Mailbox::new()),
    };
    let mailbox = Arc::clone(&handle.mailbox);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let parts = AccountParts {
        cfg,
        ledger,
        adapter,
        hub,
        history_sink,
    };
    let thread = thread::Builder::new()
        .name(format!("om-actor-{}-{:?}", handle.account_id, handle.mode))
        .spawn(move || run_account_thread(parts, mailbox, started_tx))
        .map_err(|e| format!("cannot start account thread: {e}"))?;
    let guard = AccountActorGuard {
        handle,
        thread: Some(thread),
    };
    let report = started_rx
        .recv()
        .map_err(|_| "account thread ended during startup".to_string())??;
    Ok((guard, report))
}

/// Parses `--limit` entries: `EXCHANGE:SYMBOL=PRICE` or `EXCHANGE:SYMBOL:PRODUCT=PRICE`.
pub fn parse_bounded_limit_entries(raw: &[String]) -> Result<BTreeMap<String, Price>, String> {
    raw.iter()
        .map(|entry| {
            let (key, price) = entry.split_once('=').ok_or_else(|| {
                format!(
                    "invalid --limit entry '{entry}': expected EXCHANGE:SYMBOL=PRICE or EXCHANGE:SYMBOL:PRODUCT=PRICE"
                )
            })?;
            let price = Price::from_str_exact(price.trim())
                .map_err(|e| format!("invalid price in --limit '{entry}': {e}"))?;
            Ok((key.trim().to_ascii_uppercase(), price))
        })
        .collect()
}
