//! Dedicated blocking per-account execution actor (`AGENTS.md`, `EXECUTION-INVARIANTS.md`).
//!
//! Modular layout:
//! - `mod.rs`: configuration, dual-priority `AccountActorHandle` (Halt bypasses regular queue),
//!   `AccountActorGuard`, and blocking OS thread bootstrap.
//! - `snapshot.rs`: fail-closed `ActorSnapshotCache` & `ExecutionStateProvider` implementation.
//! - `runtime.rs`: `AccountRuntime` state struct and unified `tick()` driving Paper fill drains,
//!   WS postbacks, queued order dispatches, active Flatten continuation, daily loss auto-Halt,
//!   and reconnect/periodic reconciliation.
//! - `commands.rs`: clean `&mut self` command handlers on `AccountRuntime`.

mod commands;
mod runtime;
mod snapshot;

use crate::history_sink::OffPathHistorySink;
use crate::ipc::{exit_codes, IpcCommand, IpcResponse};
use crate::market_hub::MarketHub;
use crate::reconciler::ReconciliationReport;
use om_broker::{BrokerAdapter, MarketCalendar, SntpMeasurement};
use om_domain::{OmConfig, Price, TradingMode};
use om_risk::PaperBrokerAdapter;
use om_storage::Ledger;
use std::collections::BTreeMap;
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

/// Configuration bundle passed when spawning an [`AccountActorHandle`].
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
    /// Interval between background `tick()` sweeps in milliseconds (default 50ms).
    pub tick_interval_ms: u64,
    /// Optional reference to the Paper Engine so fills reach SQLite immediately (`P1`).
    pub paper_adapter: Option<Arc<PaperBrokerAdapter>>,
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
            paper_adapter: None,
        }
    }

    /// Attaches a `PaperBrokerAdapter` so `AccountRuntime::tick` drains simulated fills
    /// immediately into the SQLite ledger without waiting for periodic reconciliation (`P1`).
    pub fn with_paper_adapter(mut self, paper: Arc<PaperBrokerAdapter>) -> Self {
        self.paper_adapter = Some(paper);
        self
    }
}

pub(crate) enum ActorMessage {
    Command {
        req_id: String,
        command: IpcCommand,
        reply: oneshot::Sender<IpcResponse>,
    },
    Shutdown,
}

/// Async-friendly handle to a dedicated blocking per-account execution actor thread.
///
/// Uses a dedicated high-priority `halt_tx` channel for [`IpcCommand::RiskHalt`] so emergency
/// Halts are NEVER refused or delayed when the ordinary command queue is full (`P1`).
#[derive(Clone)]
pub struct AccountActorHandle {
    account_id: String,
    mode: TradingMode,
    halt_tx: SyncSender<ActorMessage>,
    cmd_tx: SyncSender<ActorMessage>,
}

/// Guard holding the actor thread handle so tests and daemon shutdown join cleanly.
pub struct AccountActorGuard {
    handle: AccountActorHandle,
    thread: Option<JoinHandle<()>>,
}

impl AccountActorGuard {
    pub fn handle(&self) -> AccountActorHandle {
        self.handle.clone()
    }

    pub fn shutdown(mut self) {
        let _ = self.handle.halt_tx.send(ActorMessage::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AccountActorGuard {
    fn drop(&mut self) {
        let _ = self.handle.halt_tx.try_send(ActorMessage::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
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

    /// Sends one IPC command to the blocking actor thread and awaits its structured response.
    /// `RiskHalt` routes through the dedicated high-priority Halt channel (`P1`).
    pub async fn execute(&self, req_id: String, command: IpcCommand) -> IpcResponse {
        let is_halt = matches!(command, IpcCommand::RiskHalt { .. });
        let (reply_tx, reply_rx) = oneshot::channel();
        let msg = ActorMessage::Command {
            req_id: req_id.clone(),
            command,
            reply: reply_tx,
        };
        let send_res = if is_halt {
            self.halt_tx.try_send(msg)
        } else {
            self.cmd_tx.try_send(msg)
        };
        if send_res.is_err() {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_UNAVAILABLE",
                format!(
                    "account actor ({}/{:?}) queue is full or stopped",
                    self.account_id, self.mode
                ),
                None,
            );
        }
        match reply_rx.await {
            Ok(resp) => resp,
            Err(_) => IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_CLOSED",
                format!(
                    "account actor ({}/{:?}) terminated before replying",
                    self.account_id, self.mode
                ),
                None,
            ),
        }
    }
}

/// Spawns one dedicated blocking OS thread owning `Ledger`, `BrokerAdapter`, and `AccountExecutor`.
///
/// Startup runs WS-Buffer-First reconciliation + `recover_account` before serving commands (`E12`).
pub fn spawn_account_actor(
    cfg: AccountActorConfig,
    ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
) -> Result<(AccountActorGuard, ReconciliationReport), String> {
    let account_id = cfg.account_id.clone();
    let mode = cfg.mode;
    let (halt_tx, halt_rx) = mpsc::sync_channel::<ActorMessage>(64);
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<ActorMessage>(256);
    let (boot_tx, boot_rx) = mpsc::sync_channel::<Result<ReconciliationReport, String>>(1);

    let thread_name = format!("om-actor-{}-{:?}", account_id, mode);
    let handle_clone = AccountActorHandle {
        account_id: account_id.clone(),
        mode,
        halt_tx,
        cmd_tx,
    };

    let thread = thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            runtime::run_actor_thread(
                cfg,
                ledger,
                adapter,
                hub,
                history_sink,
                halt_rx,
                cmd_rx,
                boot_tx,
            );
        })
        .map_err(|e| format!("failed to spawn account actor thread: {e}"))?;

    let boot_report = boot_rx
        .recv()
        .map_err(|_| "account actor thread exited during startup".to_string())??;

    Ok((
        AccountActorGuard {
            handle: handle_clone,
            thread: Some(thread),
        },
        boot_report,
    ))
}

/// Parses a `BOUNDED_LIMIT` CLI specification (`"EXCHANGE:SYMBOL=PRICE"` or `"EXCHANGE:SYMBOL:PRODUCT=PRICE"`).
pub fn parse_bounded_limit_entries(raw: &[String]) -> Result<BTreeMap<String, Price>, String> {
    let mut map = BTreeMap::new();
    for entry in raw {
        let Some((key, val)) = entry.split_once('=') else {
            return Err(format!(
                "invalid --limit entry '{entry}': expected EXCHANGE:SYMBOL=PRICE or EXCHANGE:SYMBOL:PRODUCT=PRICE"
            ));
        };
        let price = Price::from_str_exact(val.trim())
            .map_err(|e| format!("invalid price in --limit '{entry}': {e}"))?;
        map.insert(key.trim().to_ascii_uppercase(), price);
    }
    Ok(map)
}
