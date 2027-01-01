//! Async Unix domain socket IPC server (`~/.om/core.sock`, mode `0600`).
//!
//! Routes lightweight market/history queries directly to [`MarketHub`] and [`OffPathHistorySink`],
//! and forwards every account-scoped command to that account's dedicated blocking
//! [`AccountActorHandle`] (never running `om-risk` or `Ledger` on a Tokio worker thread).

use crate::actor::AccountActorHandle;
use crate::history_sink::OffPathHistorySink;
use crate::ipc::{exit_codes, IpcCommand, IpcRequest, IpcResponse, IPC_SCHEMA_VERSION};
use crate::market_hub::MarketHub;
use chrono::Utc;
use om_broker::InstrumentSearchQuery;
use om_domain::TradingMode;
use om_market_history::{CandleQuery, TickQuery, TimeRange};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

/// Maximum single IPC request line size (1 MiB).
const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

/// Central router shared across all IPC connections in `om-core`.
pub struct CoreRouter {
    actors: HashMap<(String, TradingMode), AccountActorHandle>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    started_utc: chrono::DateTime<Utc>,
}

impl CoreRouter {
    pub fn new(hub: Arc<MarketHub>, history_sink: Option<Arc<OffPathHistorySink>>) -> Self {
        Self {
            actors: HashMap::new(),
            hub,
            history_sink,
            started_utc: Utc::now(),
        }
    }

    pub fn register_actor(&mut self, handle: AccountActorHandle) {
        self.actors
            .insert((handle.account_id().to_string(), handle.mode()), handle);
    }

    pub fn hub(&self) -> &Arc<MarketHub> {
        &self.hub
    }

    /// Dispatches one validated [`IpcRequest`] and returns a structured [`IpcResponse`].
    pub async fn dispatch(&self, request: IpcRequest) -> IpcResponse {
        if request.schema_version != IPC_SCHEMA_VERSION {
            return IpcResponse::err(
                request.id,
                exit_codes::INVALID_INPUT,
                "SCHEMA_VERSION_MISMATCH",
                format!(
                    "unsupported IPC schema_version {} (expected {})",
                    request.schema_version, IPC_SCHEMA_VERSION
                ),
                None,
            );
        }

        let req_id = request.id;
        match request.command {
            IpcCommand::Ping => IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "service": "om-core",
                    "schema_version": IPC_SCHEMA_VERSION,
                    "started_utc": self.started_utc,
                    "accounts": self.actors.keys().map(|(a, m)| serde_json::json!({"account_id": a, "mode": m})).collect::<Vec<_>>(),
                    "feed_health": self.hub.feed_health(Utc::now(), Instant::now()),
                }),
            ),
            IpcCommand::InstrumentsSearch {
                query,
                exchange,
                instrument_type,
                limit,
            } => {
                let q = InstrumentSearchQuery {
                    text: (!query.trim().is_empty()).then_some(query),
                    exchange,
                    expiry: None,
                    strike: None,
                    option_type: instrument_type,
                    limit: limit.clamp(1, 200),
                };
                let matches = self.hub.search_instruments(&q);
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "count": matches.len(),
                        "instruments": matches,
                    }),
                )
            }
            IpcCommand::QuoteGet {
                exchange,
                tradingsymbol,
                include_depth,
            } => {
                match self.hub.quote_snapshot(
                    exchange,
                    &tradingsymbol,
                    include_depth,
                    Utc::now(),
                    Instant::now(),
                ) {
                    Some(q) => IpcResponse::ok(req_id, serde_json::json!(q)),
                    None => IpcResponse::err(
                        req_id,
                        exit_codes::INVALID_INPUT,
                        "QUOTE_NOT_FOUND",
                        format!("no live quote cached for {exchange:?}:{tradingsymbol}"),
                        None,
                    ),
                }
            }
            IpcCommand::HistoryHealth => match &self.history_sink {
                Some(sink) => IpcResponse::ok(req_id, serde_json::json!(sink.health())),
                None => IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "HISTORY_DISABLED",
                    "market history sink is not configured",
                    None,
                ),
            },
            IpcCommand::HistoryTicks {
                instrument_token,
                from_utc,
                to_utc,
                limit,
            } => {
                let Some(sink) = &self.history_sink else {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "HISTORY_DISABLED",
                        "market history sink is not configured",
                        None,
                    );
                };
                let range = match TimeRange::new(from_utc, to_utc) {
                    Ok(r) => r,
                    Err(e) => {
                        return IpcResponse::err(
                            req_id,
                            exit_codes::INVALID_INPUT,
                            "INVALID_TIME_RANGE",
                            e.to_string(),
                            None,
                        );
                    }
                };
                let query = TickQuery {
                    instrument_token,
                    range,
                    limit,
                };
                match sink.query_ticks(&query) {
                    Ok(ticks) => IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "count": ticks.len(),
                            "ticks": ticks,
                        }),
                    ),
                    Err(e) => IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "HISTORY_QUERY_FAILED",
                        e.to_string(),
                        None,
                    ),
                }
            }
            IpcCommand::HistoryCandles {
                instrument_token,
                interval,
                from_utc,
                to_utc,
                limit,
            } => {
                let Some(sink) = &self.history_sink else {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "HISTORY_DISABLED",
                        "market history sink is not configured",
                        None,
                    );
                };
                let range = match TimeRange::new(from_utc, to_utc) {
                    Ok(r) => r,
                    Err(e) => {
                        return IpcResponse::err(
                            req_id,
                            exit_codes::INVALID_INPUT,
                            "INVALID_TIME_RANGE",
                            e.to_string(),
                            None,
                        );
                    }
                };
                let query = CandleQuery {
                    instrument_token,
                    interval,
                    range,
                    include_incomplete: false,
                    limit,
                };
                match sink.query_candles(&query) {
                    Ok(candles) => IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "count": candles.len(),
                            "candles": candles,
                        }),
                    ),
                    Err(e) => IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "HISTORY_QUERY_FAILED",
                        e.to_string(),
                        None,
                    ),
                }
            }
            other => {
                let Some((account_id, mode)) = command_account_scope(&other) else {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INVALID_INPUT,
                        "MISSING_ACCOUNT_SCOPE",
                        "command is missing an account/mode routing target",
                        None,
                    );
                };
                let Some(actor) = self.actors.get(&(account_id.to_string(), mode)) else {
                    return IpcResponse::err(
                        req_id,
                        exit_codes::INVALID_INPUT,
                        "UNKNOWN_ACCOUNT",
                        format!(
                            "no active actor registered for account '{account_id}' in {mode:?} mode"
                        ),
                        None,
                    );
                };
                actor.execute(req_id, other).await
            }
        }
    }
}

fn command_account_scope(cmd: &IpcCommand) -> Option<(&str, TradingMode)> {
    match cmd {
        IpcCommand::Doctor { account_id, mode }
        | IpcCommand::SessionStatus { account_id, mode }
        | IpcCommand::SessionPremarket { account_id, mode }
        | IpcCommand::SessionLogout { account_id, mode }
        | IpcCommand::OrderConfirmDraft {
            account_id, mode, ..
        }
        | IpcCommand::OrderCancel {
            account_id, mode, ..
        }
        | IpcCommand::OrderList {
            account_id, mode, ..
        }
        | IpcCommand::OrderShow {
            account_id, mode, ..
        }
        | IpcCommand::Positions { account_id, mode }
        | IpcCommand::Holdings { account_id, mode }
        | IpcCommand::Funds { account_id, mode }
        | IpcCommand::RiskStatus { account_id, mode }
        | IpcCommand::RiskHalt {
            account_id, mode, ..
        }
        | IpcCommand::RiskResume {
            account_id, mode, ..
        }
        | IpcCommand::RiskFlatten {
            account_id, mode, ..
        }
        | IpcCommand::ReconcileNow { account_id, mode } => Some((account_id.as_str(), *mode)),
        IpcCommand::OrderPlace(p) => Some((p.account_id.as_str(), p.mode)),
        IpcCommand::OrderModify(p) => Some((p.account_id.as_str(), p.mode)),
        IpcCommand::Ping
        | IpcCommand::InstrumentsSearch { .. }
        | IpcCommand::QuoteGet { .. }
        | IpcCommand::HistoryTicks { .. }
        | IpcCommand::HistoryCandles { .. }
        | IpcCommand::HistoryHealth => None,
    }
}

/// Running local Unix domain socket IPC server (`0600` owner-only permissions).
pub struct IpcServer {
    socket_path: PathBuf,
    listener: UnixListener,
    router: Arc<CoreRouter>,
}

impl IpcServer {
    /// Binds `socket_path` (creating parent dirs if needed, unlinking stale socket) and enforces `0600`.
    pub fn bind(socket_path: impl AsRef<Path>, router: Arc<CoreRouter>) -> Result<Self, String> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create socket parent dir '{}': {e}",
                    parent.display()
                )
            })?;
        }
        if socket_path.exists() {
            std::fs::remove_file(&socket_path).map_err(|e| {
                format!(
                    "failed to remove stale socket '{}': {e}",
                    socket_path.display()
                )
            })?;
        }
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed to bind Unix socket '{}': {e}",
                socket_path.display()
            )
        })?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| {
                format!(
                    "failed to set 0600 permissions on '{}': {e}",
                    socket_path.display()
                )
            },
        )?;
        Ok(Self {
            socket_path,
            listener,
            router,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Serves IPC connections until `shutdown_rx` receives `true`, then cleans up the socket file.
    pub async fn serve(self, mut shutdown_rx: watch::Receiver<bool>) -> Result<(), String> {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = self.listener.accept() => {
                    match accept_res {
                        Ok((stream, _)) => {
                            let router = Arc::clone(&self.router);
                            tokio::spawn(async move {
                                handle_connection(stream, router).await;
                            });
                        }
                        Err(e) => {
                            return Err(format!("IPC accept error: {e}"));
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&self.socket_path);
        Ok(())
    }
}

async fn handle_connection(stream: UnixStream, router: Arc<CoreRouter>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut buf = String::new();

    loop {
        buf.clear();
        let bytes_read = match reader.read_line(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if bytes_read > MAX_IPC_LINE_BYTES {
            let resp = IpcResponse::err(
                "oversized",
                exit_codes::INVALID_INPUT,
                "REQUEST_TOO_LARGE",
                "IPC request exceeds 1 MiB limit",
                None,
            );
            let _ = write_json_line(&mut write_half, &resp).await;
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => router.dispatch(req).await,
            Err(e) => IpcResponse::err(
                "parse-error",
                exit_codes::INVALID_INPUT,
                "INVALID_JSON",
                format!("malformed IPC request JSON: {e}"),
                None,
            ),
        };
        if write_json_line(&mut write_half, &response).await.is_err() {
            break;
        }
    }
}

async fn write_json_line(
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    response: &IpcResponse,
) -> std::io::Result<()> {
    let mut serialized = serde_json::to_string(response).unwrap_or_else(|_| {
        r#"{"schema_version":1,"id":"serialize-error","ok":false,"exit_code":6,"error":{"code":"SERIALIZE_ERROR","message":"failed to serialize response","exit_code":6}}"#.to_string()
    });
    serialized.push('\n');
    write_half.write_all(serialized.as_bytes()).await?;
    write_half.flush().await
}
