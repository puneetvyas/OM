//! Async Unix domain socket IPC server (`~/.om/core.sock`, mode `0600`).
//!
//! Safety & hardening invariants:
//! - Exclusive sibling lock + socket-type check + live-owner probe: never deletes an
//!   ordinary file at `OM_SOCKET` and never unlinks a socket owned by a live `om-core` daemon.
//! - Bounded line reading: enforces `MAX_IPC_LINE_BYTES` (1 MiB) *during* read via
//!   `AsyncReadExt::take` so unbounded input without newlines can never OOM the daemon.
//! - Analytical history queries (`HistoryTicks`, `HistoryCandles`) execute on `spawn_blocking`
//!   so DuckDB queries never stall Tokio async workers.

use crate::actor::AccountActorHandle;
use crate::history_sink::OffPathHistorySink;
use crate::lock::ExclusiveFileLock;
use crate::market_data::MarketHub;
use chrono::{DateTime, Utc};
use om_broker::{InstrumentSearchQuery, SubscriptionPriority};
use om_domain::{Exchange, TradingMode};
use om_ipc::{exit_codes, IpcCommand, IpcRequest, IpcResponse, IPC_SCHEMA_VERSION};
use om_market_history::{CandleQuery, MarketHistoryError, TickQuery, TimeRange};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

/// Maximum single IPC request line size (1 MiB), enforced *before* buffering unbounded lines.
pub const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

/// Central router shared across all IPC connections in `om-core`.
pub struct CoreRouter {
    actors: HashMap<(String, TradingMode), AccountActorHandle>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    started_utc: DateTime<Utc>,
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

    /// Answers one request.
    pub async fn dispatch(&self, request: IpcRequest) -> IpcResponse {
        let id = request.id;
        if request.schema_version != IPC_SCHEMA_VERSION {
            return IpcResponse::err(
                id,
                exit_codes::INVALID_INPUT,
                "SCHEMA_VERSION_MISMATCH",
                format!(
                    "unsupported IPC schema_version {} (expected {IPC_SCHEMA_VERSION})",
                    request.schema_version
                ),
                None,
            );
        }
        if let Some((account_id, mode)) = request.command.account_scope() {
            return match self.actors.get(&(account_id.to_string(), mode)) {
                Some(actor) => actor.execute(id, request.command).await,
                None => IpcResponse::err(
                    id,
                    exit_codes::INVALID_INPUT,
                    "UNKNOWN_ACCOUNT",
                    format!("no account '{account_id}' is running in {mode:?} mode"),
                    None,
                ),
            };
        }
        match self.answer_shared(request.command).await {
            Ok(data) => IpcResponse::ok(id, data),
            Err(e) => IpcResponse::err(id, e.exit_code, e.code, e.message, None),
        }
    }

    /// Answers a command that is not about an account.
    async fn answer_shared(&self, command: IpcCommand) -> Result<Value, SharedError> {
        match command {
            IpcCommand::InstrumentsSearch {
                query,
                exchange,
                instrument_type,
                expiry,
                strike,
                limit,
            } => {
                let matches = self.hub.instruments().search(&InstrumentSearchQuery {
                    text: (!query.trim().is_empty()).then_some(query),
                    exchange,
                    expiry,
                    strike,
                    option_type: instrument_type,
                    limit: limit.clamp(1, 200),
                });
                Ok(json!({ "count": matches.len(), "instruments": matches }))
            }
            IpcCommand::QuoteGet {
                exchange,
                tradingsymbol,
                include_depth,
            } => self.quote(exchange, &tradingsymbol, include_depth),
            IpcCommand::QuotesBatch {
                instruments,
                include_depth,
            } => self.quotes_batch(&instruments, include_depth),
            IpcCommand::HistoryHealth => {
                let health = self.with_history(|sink| Ok(sink.health())).await?;
                Ok(json!(health))
            }
            IpcCommand::HistoryTicks {
                instrument_token,
                from_utc,
                to_utc,
                limit,
            } => {
                let query = TickQuery {
                    instrument_token,
                    range: time_range(from_utc, to_utc)?,
                    limit,
                };
                let ticks = self
                    .with_history(move |sink| sink.query_ticks(&query))
                    .await?;
                Ok(json!({ "count": ticks.len(), "ticks": ticks }))
            }
            IpcCommand::HistoryCandles {
                instrument_token,
                interval,
                from_utc,
                to_utc,
                limit,
                include_incomplete,
            } => {
                let query = CandleQuery {
                    instrument_token,
                    interval,
                    range: time_range(from_utc, to_utc)?,
                    include_incomplete,
                    limit,
                };
                let candles = self
                    .with_history(move |sink| sink.query_candles(&query))
                    .await?;
                Ok(json!({ "count": candles.len(), "candles": candles }))
            }
            // Account commands were routed by `dispatch`; only `Ping` is left.
            _ => Ok(json!({
                "service": "om-core",
                "schema_version": IPC_SCHEMA_VERSION,
                "started_utc": self.started_utc,
                "accounts": self
                    .actors
                    .keys()
                    .map(|(account_id, mode)| json!({ "account_id": account_id, "mode": mode }))
                    .collect::<Vec<_>>(),
                "feed_health": self.hub.feed_health(Utc::now(), Instant::now()),
            })),
        }
    }

    /// Asking for a quote also subscribes to it, so the first request for an instrument may find
    /// nothing yet.
    fn quote(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        include_depth: bool,
    ) -> Result<Value, SharedError> {
        self.hub
            .subscribe(exchange, tradingsymbol, SubscriptionPriority::ActivePanel);
        self.hub
            .quote_snapshot(
                exchange,
                tradingsymbol,
                include_depth,
                Utc::now(),
                Instant::now(),
            )
            .map(|quote| json!(quote))
            .ok_or_else(|| {
                let name = format!("{exchange:?}:{tradingsymbol}");
                let message = if self.hub.find_instrument(exchange, tradingsymbol).is_some() {
                    format!("no price received yet for {name}; try again in a moment")
                } else {
                    format!("{name} is not in today's instrument list")
                };
                SharedError::new(exit_codes::INVALID_INPUT, "QUOTE_NOT_FOUND", message)
            })
    }

    /// Batch quote read & subscription (`MKT-3`, `MKT-4`). Rejects empty or oversized (`> 200`)
    /// batches; missing/un-ticked symbols are returned in `missing` rather than failing the batch.
    fn quotes_batch(
        &self,
        instruments: &[(Exchange, String)],
        include_depth: bool,
    ) -> Result<Value, SharedError> {
        if instruments.is_empty() || instruments.len() > 200 {
            return Err(SharedError::new(
                exit_codes::INVALID_INPUT,
                "INVALID_BATCH_SIZE",
                format!(
                    "quotes_batch expects 1..=200 instruments (got {})",
                    instruments.len()
                ),
            ));
        }
        let priority = if include_depth {
            SubscriptionPriority::ActivePanel
        } else {
            SubscriptionPriority::Watchlist
        };
        let now_utc = Utc::now();
        let now_mono = Instant::now();
        let mut quotes = Vec::new();
        let mut missing = Vec::new();
        for (exchange, tradingsymbol) in instruments {
            if self.hub.find_instrument(*exchange, tradingsymbol).is_some() {
                self.hub.subscribe(*exchange, tradingsymbol, priority);
            }
            match self.hub.quote_snapshot(
                *exchange,
                tradingsymbol,
                include_depth,
                now_utc,
                now_mono,
            ) {
                Some(quote) => quotes.push(quote),
                None => missing.push(format!("{exchange:?}:{tradingsymbol}")),
            }
        }
        Ok(json!({ "quotes": quotes, "missing": missing }))
    }

    /// Runs a history query on a blocking thread, so a slow disk never delays other connections.
    async fn with_history<T: Send + 'static>(
        &self,
        work: impl FnOnce(&OffPathHistorySink) -> Result<T, MarketHistoryError> + Send + 'static,
    ) -> Result<T, SharedError> {
        let failed =
            |code, message: String| SharedError::new(exit_codes::INFRA_ERROR, code, message);
        let sink = self.history_sink.clone().ok_or_else(|| {
            failed(
                "HISTORY_DISABLED",
                "market history is not configured".into(),
            )
        })?;
        tokio::task::spawn_blocking(move || work(&sink))
            .await
            .map_err(|e| failed("HISTORY_TASK_FAILED", e.to_string()))?
            .map_err(|e| failed("HISTORY_QUERY_FAILED", e.to_string()))
    }
}

/// Failure of a command that is not about an account.
struct SharedError {
    exit_code: u8,
    code: &'static str,
    message: String,
}

impl SharedError {
    fn new(exit_code: u8, code: &'static str, message: String) -> Self {
        Self {
            exit_code,
            code,
            message,
        }
    }
}

fn time_range(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<TimeRange, SharedError> {
    TimeRange::new(from, to).map_err(|e| {
        SharedError::new(
            exit_codes::INVALID_INPUT,
            "INVALID_TIME_RANGE",
            e.to_string(),
        )
    })
}

/// Running local Unix domain socket IPC server (`0600` owner-only permissions) guarded by an
/// exclusive sibling lock so two daemons can never steal or overwrite the same socket.
pub struct IpcServer {
    socket_path: PathBuf,
    _socket_lock: ExclusiveFileLock,
    listener: UnixListener,
    router: Arc<CoreRouter>,
}

impl IpcServer {
    /// Binds `socket_path` safely:
    /// 1. Acquires an exclusive non-blocking lock on `<socket_path>.lock`.
    /// 2. Refuses to delete any existing path that is NOT a Unix domain socket (never destroys ordinary files!).
    /// 3. Probes an existing socket with `UnixStream::connect`; refuses if a live daemon responds.
    /// 4. Binds the listener and immediately sets permissions to `0600`.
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

        // First refuse to overwrite any existing non-socket file BEFORE touching anything.
        if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing to remove non-socket path '{}' (OM_SOCKET must point to a socket path)",
                    socket_path.display()
                ));
            }
        }

        // Acquire exclusive sibling lock so two daemons cannot race on the same socket path.
        let mut lock_os = socket_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let socket_lock = ExclusiveFileLock::acquire(PathBuf::from(lock_os))?;

        // Re-check existing socket after acquiring lock: if a live owner answers, refuse!
        if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "refusing to remove non-socket path '{}'",
                    socket_path.display()
                ));
            }
            if std::os::unix::net::UnixStream::connect(&socket_path).is_ok() {
                return Err(format!(
                    "another om-core daemon is already listening on '{}'",
                    socket_path.display()
                ));
            }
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
            _socket_lock: socket_lock,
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
                _ = crate::wait_for_shutdown(&mut shutdown_rx) => break,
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

/// Reads at most `max_bytes + 1` bytes of a single line from `reader` so unbounded input without a
/// newline can never allocate more than `max_bytes + 1` bytes.
pub async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, BoundedLineError> {
    let mut raw = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(limit);
    let n = limited
        .read_until(b'\n', &mut raw)
        .await
        .map_err(BoundedLineError::Io)?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > max_bytes {
        return Err(BoundedLineError::TooLarge { max_bytes });
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| BoundedLineError::InvalidUtf8)
}

#[derive(Debug)]
pub enum BoundedLineError {
    TooLarge { max_bytes: usize },
    InvalidUtf8,
    Io(std::io::Error),
}

async fn handle_connection(stream: UnixStream, router: Arc<CoreRouter>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let line = match read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES).await {
            Ok(Some(s)) => s,
            Ok(None) => break,
            Err(BoundedLineError::TooLarge { .. }) => {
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
            Err(BoundedLineError::InvalidUtf8) => {
                let resp = IpcResponse::err(
                    "invalid-utf8",
                    exit_codes::INVALID_INPUT,
                    "INVALID_UTF8",
                    "IPC request contains invalid UTF-8 bytes",
                    None,
                );
                let _ = write_json_line(&mut write_half, &resp).await;
                break;
            }
            Err(BoundedLineError::Io(_)) => break,
        };
        let trimmed = line.trim();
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
