//! Companion CLI library (`tt`, Phase 1D-2, `CLI-1..8`).
//!
//! Talks exclusively to `om-core` over the local Unix domain socket (`~/.om/core.sock`, `0600`).
//! Never holds credentials or talks directly to a broker.

use chrono::{DateTime, Utc};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use om_core::{
    exit_codes, parse_bounded_limit_entries, send_ipc_request_typed, CandleInterval, IpcCommand,
    IpcRequest, IpcResponse, IpcTransportError, ModifyOrderParams, PlaceOrderParams,
};
use om_domain::{
    Exchange, MarketProtection, OrderRole, OrderType, Price, Product, Side, TradingMode, Validity,
};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

/// OM Trading Terminal companion CLI (`tt`).
///
/// Preview-by-default: mutating commands show a dry-run preview unless `--confirm` is passed.
/// Default mode is Paper; pass `--live` for Live accounts.
#[derive(Debug, Parser)]
#[command(
    name = "tt",
    version,
    about = "OM Order Management Terminal CLI (preview-first, paper-by-default)",
    after_help = "EXAMPLES:\n  tt doctor --json\n  tt quote NSE:INFY --depth\n  tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500.00\n  tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500.00 --confirm --request-id req-001\n  tt risk halt --note \"Manual emergency stop\"\n  tt risk flatten --confirm --note \"EOD close\""
)]
pub struct Cli {
    /// Path to `om-core` Unix domain socket (default: $OM_SOCKET or ~/.om/core.sock).
    #[arg(long, global = true)]
    pub socket: Option<PathBuf>,

    /// Account identifier (default: $OM_ACCOUNT_ID or PAPER-DEFAULT).
    #[arg(long, global = true)]
    pub account: Option<String>,

    /// Target Live trading mode instead of default Paper mode (`CLI-3`).
    #[arg(long, global = true, default_value_t = false)]
    pub live: bool,

    /// Emit versioned machine-readable JSON on stdout (`CLI-4`). Diagnostics go to stderr.
    #[arg(long, global = true, default_value_t = false)]
    pub json: bool,

    /// IPC request timeout in seconds.
    #[arg(long, global = true, default_value_t = 15)]
    pub timeout_secs: u64,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Check `om-core` daemon liveness and registered accounts.
    Ping,
    /// Run 7-point pre-market checks, audit chain verification, feed health & history sink status.
    Doctor,
    /// Manage or inspect broker session state and pre-market readiness.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Fetch latest quote (and optional 5-level depth) from `om-core`.
    Quote {
        /// Instrument in `EXCHANGE:SYMBOL` format (e.g. `NSE:INFY`, `MCX:CRUDEOIL26JULFUT`).
        symbol: String,
        /// Include 5-level buy/sell market depth.
        #[arg(long, default_value_t = false)]
        depth: bool,
    },
    /// Search the local daily instrument master.
    Instruments {
        #[command(subcommand)]
        action: InstrumentsAction,
    },
    /// Preview, place, modify, cancel, list, or inspect orders (`CLI-2`, `CLI-3`, `CLI-6`).
    Order {
        #[command(subcommand)]
        action: OrderAction,
    },
    /// Show net and day positions (`POS-1`).
    Positions,
    /// Show Demat CNC holdings.
    Holdings,
    /// Show available funds and segment margin utilisation (`POS-6`).
    Funds,
    /// View risk limits/status or execute Halt, Resume, and Flatten (`STP-1..6`).
    Risk {
        #[command(subcommand)]
        action: RiskActionCmd,
    },
    /// Trigger an immediate broker reconciliation cycle (`ADR-09`, `ADR-13`).
    Reconcile,
    /// Query analytical market history and off-path sink health (`ADR-23`).
    History {
        #[command(subcommand)]
        action: HistoryAction,
    },
    /// Generate shell completion scripts (`CLI-8`).
    Completions {
        #[arg(value_enum)]
        shell: ShellArg,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ShellArg {
    Zsh,
    Bash,
    Fish,
}

#[derive(Debug, Subcommand)]
pub enum SessionAction {
    /// Show current session status and adapter mode.
    Status,
    /// Run 7-point pre-market readiness evaluation (`ACC-3`).
    Premarket,
    /// Acknowledge session logout.
    Logout,
}

#[derive(Debug, Subcommand)]
pub enum InstrumentsAction {
    /// Search loaded instruments by symbol/name/exchange/type.
    Search {
        query: String,
        #[arg(long)]
        exchange: Option<String>,
        #[arg(long = "type")]
        instrument_type: Option<String>,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
}

#[derive(Debug, Args)]
pub struct OrderPlaceArgs {
    /// Instrument in `EXCHANGE:SYMBOL` format (e.g. `NSE:INFY`).
    pub symbol: String,
    /// Order quantity (positive integer).
    #[arg(long)]
    pub qty: u64,
    /// Product type (`CNC`, `MIS`, `NRML`).
    #[arg(long, default_value = "CNC")]
    pub product: String,
    /// Order type (`MARKET`, `LIMIT`, `SL`, `SL-M`).
    #[arg(long = "type", default_value = "LIMIT")]
    pub order_type: String,
    /// Limit price (required for `LIMIT` and `SL`).
    #[arg(long)]
    pub price: Option<String>,
    /// Trigger price (required for `SL` and `SL-M`).
    #[arg(long)]
    pub trigger: Option<String>,
    /// Planned protective stop price for `RSK-3` risk-to-stop check.
    #[arg(long)]
    pub stop: Option<String>,
    /// Order validity (`DAY` or `IOC`).
    #[arg(long, default_value = "DAY")]
    pub validity: String,
    /// Order role (`ENTRY`, `EXIT`, `FLATTEN`, `BASKET`).
    #[arg(long, default_value = "ENTRY")]
    pub role: String,
    /// Caller idempotency key (`CLI-6`, `ACT-2`).
    #[arg(long)]
    pub request_id: Option<String>,
    /// Execute the order instead of printing a dry-run preview (`CLI-3`).
    #[arg(long, default_value_t = false)]
    pub confirm: bool,
    /// Confirm warning-level risk checks (`RSK-2`, `RSK-7`, `RSK-10`).
    #[arg(long, default_value_t = false)]
    pub confirm_warnings: bool,
    /// Optional audit override note.
    #[arg(long)]
    pub note: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum OrderAction {
    /// Preview or place a BUY order.
    Buy(OrderPlaceArgs),
    /// Preview or place a SELL order.
    Sell(OrderPlaceArgs),
    /// Preview or confirm a previously saved warning `Draft` order by internal UUID (`CLI-1..3`).
    ConfirmDraft {
        internal_id: Uuid,
        /// Execute the saved draft instead of printing a dry-run preview (`CLI-3`).
        #[arg(long, default_value_t = false)]
        confirm: bool,
        #[arg(long)]
        note: Option<String>,
    },
    /// Preview or modify a live order in place.
    Modify {
        internal_id: Uuid,
        #[arg(long)]
        qty: Option<u64>,
        #[arg(long)]
        price: Option<String>,
        #[arg(long)]
        trigger: Option<String>,
        #[arg(long = "type")]
        order_type: Option<String>,
        #[arg(long)]
        validity: Option<String>,
        #[arg(long, default_value_t = false)]
        confirm: bool,
        #[arg(long, default_value_t = false)]
        confirm_warnings: bool,
        #[arg(long)]
        note: Option<String>,
    },
    /// Preview or cancel an order by internal UUID.
    Cancel {
        internal_id: Uuid,
        #[arg(long, default_value = "Operator cancel via tt")]
        reason: String,
        #[arg(long, default_value_t = false)]
        confirm: bool,
    },
    /// List orders for the selected account and mode.
    List {
        /// Show only non-terminal open orders.
        #[arg(long, default_value_t = false)]
        open: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect one order by internal UUID.
    Show { internal_id: Uuid },
}

#[derive(Debug, Subcommand)]
pub enum RiskActionCmd {
    /// Display halt status, active/pending risk limits, queue stats, and active Flatten sessions.
    Status,
    /// Immediately halt trading and cancel non-protective open orders (NO confirmation required, `STP-1`).
    Halt {
        #[arg(long)]
        note: Option<String>,
    },
    /// Resume trading from Halt (requires `--confirm` and non-empty `--note`, `STP-5`).
    Resume {
        #[arg(long)]
        note: String,
        #[arg(long, default_value_t = false)]
        confirm: bool,
    },
    /// Halt and flatten all or selected open positions (requires `--confirm`, `STP-2`).
    Flatten {
        #[arg(long, default_value_t = false)]
        confirm: bool,
        /// Optional `EXCHANGE:SYMBOL` targets (repeatable). Defaults to all positions.
        #[arg(long = "symbol")]
        symbols: Vec<String>,
        /// Optional bounded limit close prices (`EXCHANGE:SYMBOL=PRICE` or `EXCHANGE:SYMBOL:PRODUCT=PRICE`)
        /// for stale-feed exits (`ADR-19`).
        #[arg(long = "limit")]
        limits: Vec<String>,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HistoryAction {
    /// Show market history store & off-path ingestion sink health.
    Health,
    /// Query stored ticks for an instrument token.
    Ticks {
        token: u64,
        #[arg(long)]
        from: DateTime<Utc>,
        #[arg(long)]
        to: DateTime<Utc>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Query stored OHLCV candles for an instrument token.
    Candles {
        token: u64,
        /// Interval: `1m`, `5m`, `15m`, `1h`, `1d`.
        #[arg(long, default_value = "1m")]
        interval: String,
        #[arg(long)]
        from: DateTime<Utc>,
        #[arg(long)]
        to: DateTime<Utc>,
        #[arg(long)]
        limit: Option<usize>,
    },
}

/// Resolves the default `om-core` Unix domain socket path.
pub fn resolve_socket_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Ok(env_path) = std::env::var("OM_SOCKET") {
        if !env_path.trim().is_empty() {
            return PathBuf::from(env_path);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".om").join("core.sock");
    }
    PathBuf::from(".om").join("core.sock")
}

/// Resolves the target account ID.
pub fn resolve_account_id(explicit: Option<String>) -> String {
    if let Some(a) = explicit {
        return a;
    }
    if let Ok(env_acc) = std::env::var("OM_ACCOUNT_ID") {
        if !env_acc.trim().is_empty() {
            return env_acc;
        }
    }
    "PAPER-DEFAULT".to_string()
}

/// Parses `"EXCHANGE:SYMBOL"` (e.g. `"NSE:INFY"`).
pub fn parse_exchange_symbol(raw: &str) -> Result<(Exchange, String), String> {
    let Some((ex_str, sym_str)) = raw.split_once(':') else {
        return Err(format!(
            "invalid symbol '{raw}': expected EXCHANGE:SYMBOL (e.g. NSE:INFY)"
        ));
    };
    let ex = parse_exchange(ex_str)?;
    let sym = sym_str.trim().to_ascii_uppercase();
    if sym.is_empty() {
        return Err(format!("missing tradingsymbol in '{raw}'"));
    }
    Ok((ex, sym))
}

pub fn parse_exchange(raw: &str) -> Result<Exchange, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NSE" => Ok(Exchange::NSE),
        "BSE" => Ok(Exchange::BSE),
        "NFO" => Ok(Exchange::NFO),
        "BFO" => Ok(Exchange::BFO),
        "CDS" => Ok(Exchange::CDS),
        "MCX" => Ok(Exchange::MCX),
        other => Err(format!(
            "unsupported exchange '{other}' (expected NSE, BSE, NFO, BFO, CDS, or MCX)"
        )),
    }
}

fn parse_product(raw: &str) -> Result<Product, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CNC" => Ok(Product::CNC),
        "MIS" => Ok(Product::MIS),
        "NRML" => Ok(Product::NRML),
        other => Err(format!(
            "unsupported product '{other}' (expected CNC, MIS, or NRML)"
        )),
    }
}

fn parse_order_type(raw: &str) -> Result<OrderType, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "MARKET" => Ok(OrderType::Market),
        "LIMIT" => Ok(OrderType::Limit),
        "SL" => Ok(OrderType::StopLossLimit),
        "SL-M" | "SLM" => Ok(OrderType::StopLossMarket),
        other => Err(format!(
            "unsupported order type '{other}' (expected MARKET, LIMIT, SL, or SL-M)"
        )),
    }
}

fn parse_validity(raw: &str) -> Result<Validity, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "DAY" => Ok(Validity::Day),
        "IOC" => Ok(Validity::Ioc),
        other => Err(format!(
            "unsupported validity '{other}' (expected DAY or IOC)"
        )),
    }
}

fn parse_role(raw: &str) -> Result<OrderRole, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "ENTRY" | "E" => Ok(OrderRole::Entry),
        "EXIT" | "STOP" | "X" => Ok(OrderRole::ExitOrStop),
        "FLATTEN" | "F" => Ok(OrderRole::Flatten),
        "BASKET" | "B" => Ok(OrderRole::Basket),
        other => Err(format!(
            "unsupported role '{other}' (expected ENTRY, EXIT, FLATTEN, or BASKET)"
        )),
    }
}

fn parse_interval(raw: &str) -> Result<CandleInterval, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(CandleInterval::Minute1),
        "5m" => Ok(CandleInterval::Minute5),
        "15m" => Ok(CandleInterval::Minute15),
        "1h" => Ok(CandleInterval::Hour1),
        "1d" => Ok(CandleInterval::Day1),
        other => Err(format!(
            "unsupported candle interval '{other}' (expected 1m, 5m, 15m, 1h, or 1d)"
        )),
    }
}

fn parse_opt_price(raw: &Option<String>, field: &str) -> Result<Option<Price>, String> {
    raw.as_deref()
        .map(|s| Price::from_str_exact(s.trim()).map_err(|e| format!("invalid {field} '{s}': {e}")))
        .transpose()
}

/// Converts a parsed [`Cli`] command into an [`IpcCommand`] (returning `None` for local-only
/// commands like `completions`).
pub fn build_ipc_command(cli: &Cli) -> Result<Option<IpcCommand>, String> {
    let account_id = resolve_account_id(cli.account.clone());
    let mode = if cli.live {
        TradingMode::Live
    } else {
        TradingMode::Paper
    };

    let cmd = match &cli.command {
        Commands::Completions { .. } => return Ok(None),
        Commands::Ping => IpcCommand::Ping,
        Commands::Doctor => IpcCommand::Doctor { account_id, mode },
        Commands::Session { action } => match action {
            SessionAction::Status => IpcCommand::SessionStatus { account_id, mode },
            SessionAction::Premarket => IpcCommand::SessionPremarket { account_id, mode },
            SessionAction::Logout => IpcCommand::SessionLogout { account_id, mode },
        },
        Commands::Quote { symbol, depth } => {
            let (exchange, tradingsymbol) = parse_exchange_symbol(symbol)?;
            IpcCommand::QuoteGet {
                exchange,
                tradingsymbol,
                include_depth: *depth,
            }
        }
        Commands::Instruments { action } => match action {
            InstrumentsAction::Search {
                query,
                exchange,
                instrument_type,
                limit,
            } => IpcCommand::InstrumentsSearch {
                query: query.clone(),
                exchange: exchange.as_deref().map(parse_exchange).transpose()?,
                instrument_type: instrument_type.clone(),
                limit: *limit,
            },
        },
        Commands::Order { action } => match action {
            OrderAction::Buy(args) => build_place_command(account_id, mode, Side::Buy, args)?,
            OrderAction::Sell(args) => build_place_command(account_id, mode, Side::Sell, args)?,
            OrderAction::ConfirmDraft {
                internal_id,
                confirm,
                note,
            } => IpcCommand::OrderConfirmDraft {
                account_id,
                mode,
                internal_id: *internal_id,
                confirm: *confirm,
                override_note: note.clone(),
            },
            OrderAction::Modify {
                internal_id,
                qty,
                price,
                trigger,
                order_type,
                validity,
                confirm,
                confirm_warnings,
                note,
            } => IpcCommand::OrderModify(Box::new(ModifyOrderParams {
                account_id,
                mode,
                internal_id: *internal_id,
                new_order_type: order_type.as_deref().map(parse_order_type).transpose()?,
                new_validity: validity.as_deref().map(parse_validity).transpose()?,
                new_quantity: *qty,
                new_price: parse_opt_price(price, "price")?,
                new_trigger_price: parse_opt_price(trigger, "trigger")?,
                new_market_protection: None,
                confirm: *confirm,
                confirm_warnings: *confirm_warnings,
                override_note: note.clone(),
            })),
            OrderAction::Cancel {
                internal_id,
                reason,
                confirm,
            } => IpcCommand::OrderCancel {
                account_id,
                mode,
                internal_id: *internal_id,
                reason: reason.clone(),
                confirm: *confirm,
            },
            OrderAction::List { open, limit } => IpcCommand::OrderList {
                account_id,
                mode,
                open_only: *open,
                limit: *limit,
            },
            OrderAction::Show { internal_id } => IpcCommand::OrderShow {
                account_id,
                mode,
                internal_id: *internal_id,
            },
        },
        Commands::Positions => IpcCommand::Positions { account_id, mode },
        Commands::Holdings => IpcCommand::Holdings { account_id, mode },
        Commands::Funds => IpcCommand::Funds { account_id, mode },
        Commands::Risk { action } => match action {
            RiskActionCmd::Status => IpcCommand::RiskStatus { account_id, mode },
            RiskActionCmd::Halt { note } => IpcCommand::RiskHalt {
                account_id,
                mode,
                note: note.clone(),
            },
            RiskActionCmd::Resume { note, confirm } => IpcCommand::RiskResume {
                account_id,
                mode,
                confirm: *confirm,
                note: note.clone(),
            },
            RiskActionCmd::Flatten {
                confirm,
                symbols,
                limits,
                note,
            } => {
                let parsed_syms = if symbols.is_empty() {
                    None
                } else {
                    let mut out = Vec::with_capacity(symbols.len());
                    for s in symbols {
                        out.push(parse_exchange_symbol(s)?);
                    }
                    Some(out)
                };
                let bounded_limit_prices = if limits.is_empty() {
                    None
                } else {
                    Some(parse_bounded_limit_entries(limits)?)
                };
                IpcCommand::RiskFlatten {
                    account_id,
                    mode,
                    confirm: *confirm,
                    note: note.clone(),
                    symbols: parsed_syms,
                    bounded_limit_prices,
                }
            }
        },
        Commands::Reconcile => IpcCommand::ReconcileNow { account_id, mode },
        Commands::History { action } => match action {
            HistoryAction::Health => IpcCommand::HistoryHealth,
            HistoryAction::Ticks {
                token,
                from,
                to,
                limit,
            } => IpcCommand::HistoryTicks {
                instrument_token: *token,
                from_utc: *from,
                to_utc: *to,
                limit: *limit,
            },
            HistoryAction::Candles {
                token,
                interval,
                from,
                to,
                limit,
            } => IpcCommand::HistoryCandles {
                instrument_token: *token,
                interval: parse_interval(interval)?,
                from_utc: *from,
                to_utc: *to,
                limit: *limit,
            },
        },
    };
    Ok(Some(cmd))
}

fn build_place_command(
    account_id: String,
    mode: TradingMode,
    side: Side,
    args: &OrderPlaceArgs,
) -> Result<IpcCommand, String> {
    let (exchange, tradingsymbol) = parse_exchange_symbol(&args.symbol)?;
    let product = parse_product(&args.product)?;
    let order_type = parse_order_type(&args.order_type)?;
    let validity = parse_validity(&args.validity)?;
    let role = parse_role(&args.role)?;
    let price = parse_opt_price(&args.price, "price")?;
    let trigger_price = parse_opt_price(&args.trigger, "trigger")?;
    let planned_stop_price = parse_opt_price(&args.stop, "stop")?;
    let market_protection = match order_type {
        OrderType::Market | OrderType::StopLossMarket => Some(MarketProtection::Auto),
        OrderType::Limit | OrderType::StopLossLimit => None,
    };

    let request_id = if args.confirm {
        Some(
            args.request_id
                .clone()
                .unwrap_or_else(|| format!("tt-{}", Uuid::new_v4())),
        )
    } else {
        args.request_id.clone()
    };

    Ok(IpcCommand::OrderPlace(Box::new(PlaceOrderParams {
        account_id,
        mode,
        exchange,
        tradingsymbol,
        side,
        product,
        order_type,
        validity,
        quantity: args.qty,
        price,
        trigger_price,
        planned_stop_price,
        market_protection,
        role,
        request_id,
        confirm: args.confirm,
        confirm_warnings: args.confirm_warnings,
        override_note: args.note.clone(),
    })))
}

/// Returns `true` if `cmd` is a confirmed order mutation whose post-send timeout must return
/// exit code `7` (`UNKNOWN_ORDER`, `P1`).
fn is_confirmed_order_mutation(cmd: &IpcCommand) -> bool {
    match cmd {
        IpcCommand::OrderPlace(p) => p.confirm,
        IpcCommand::OrderConfirmDraft { confirm, .. } => *confirm,
        IpcCommand::OrderModify(p) => p.confirm,
        _ => false,
    }
}

fn order_request_id(cmd: &IpcCommand) -> Option<&str> {
    match cmd {
        IpcCommand::OrderPlace(p) => p.request_id.as_deref(),
        _ => None,
    }
}

/// Runs `tt` against `stdout` / `stderr` over the real `om-core` Unix domain socket and returns
/// the deterministic `CLI-5` exit code (`0..7`).
pub fn execute_cli<W1: Write, W2: Write>(cli: Cli, stdout: &mut W1, stderr: &mut W2) -> u8 {
    let socket_path = resolve_socket_path(cli.socket.clone());
    let timeout = Duration::from_secs(cli.timeout_secs.max(1));
    execute_cli_with_typed_sender(cli, stdout, stderr, |request| {
        send_ipc_request_typed(&socket_path, request, timeout)
    })
}

/// Runs `tt` using an injected typed IPC transport function (enabling full CLI contract tests,
/// including post-send timeout exit-7 handling, without requiring OS socket privileges).
pub fn execute_cli_with_typed_sender<W1, W2, F>(
    cli: Cli,
    stdout: &mut W1,
    stderr: &mut W2,
    sender: F,
) -> u8
where
    W1: Write,
    W2: Write,
    F: FnOnce(&IpcRequest) -> Result<IpcResponse, IpcTransportError>,
{
    if let Commands::Completions { shell } = cli.command {
        let mut cmd = Cli::command();
        let target = match shell {
            ShellArg::Zsh => Shell::Zsh,
            ShellArg::Bash => Shell::Bash,
            ShellArg::Fish => Shell::Fish,
        };
        generate(target, &mut cmd, "tt", stdout);
        return exit_codes::OK;
    }

    let ipc_cmd = match build_ipc_command(&cli) {
        Ok(Some(c)) => c,
        Ok(None) => return exit_codes::OK,
        Err(msg) => {
            emit_client_error(
                cli.json,
                exit_codes::INVALID_INPUT,
                "INVALID_INPUT",
                &msg,
                None,
                stdout,
                stderr,
            );
            return exit_codes::INVALID_INPUT;
        }
    };

    let mutating_order = is_confirmed_order_mutation(&ipc_cmd);
    let req_id_tag = order_request_id(&ipc_cmd).map(ToOwned::to_owned);
    if mutating_order {
        if let Some(ref rid) = req_id_tag {
            let _ = writeln!(stderr, "request_id={rid}");
        }
    }

    let request = IpcRequest::new(ipc_cmd);

    match sender(&request) {
        Ok(resp) => {
            render_response(&resp, cli.json, stdout, stderr);
            resp.exit_code
        }
        Err(IpcTransportError::AmbiguousAfterSend(err_msg)) if mutating_order => {
            // P1: Request already reached `om-core`; order may be sent or live! Return exit 7!
            let detail = serde_json::json!({
                "request_id": req_id_tag,
                "warning": "Request was sent to om-core before timing out; order may be live. Do NOT resend with a new request_id; inspect with `tt order list` or `tt reconcile`.",
            });
            emit_client_error(
                cli.json,
                exit_codes::UNKNOWN_ORDER,
                "ORDER_IPC_TIMEOUT_AMBIGUOUS",
                &err_msg,
                Some(detail),
                stdout,
                stderr,
            );
            exit_codes::UNKNOWN_ORDER
        }
        Err(err) => {
            emit_client_error(
                cli.json,
                exit_codes::INFRA_ERROR,
                "IPC_UNAVAILABLE",
                &err.to_string(),
                req_id_tag.map(|rid| serde_json::json!({ "request_id": rid })),
                stdout,
                stderr,
            );
            exit_codes::INFRA_ERROR
        }
    }
}

/// Convenience wrapper for string-error transport closures.
pub fn execute_cli_with_sender<W1, W2, F>(
    cli: Cli,
    stdout: &mut W1,
    stderr: &mut W2,
    sender: F,
) -> u8
where
    W1: Write,
    W2: Write,
    F: FnOnce(&IpcRequest) -> Result<IpcResponse, String>,
{
    execute_cli_with_typed_sender(cli, stdout, stderr, |req| {
        sender(req).map_err(IpcTransportError::BeforeSend)
    })
}

fn emit_client_error<W1: Write, W2: Write>(
    json: bool,
    exit_code: u8,
    code: &str,
    message: &str,
    detail: Option<serde_json::Value>,
    stdout: &mut W1,
    stderr: &mut W2,
) {
    if json {
        let resp = IpcResponse::err("client", exit_code, code, message, detail);
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string())
        );
    }
    let _ = writeln!(stderr, "error [{code}]: {message}");
}

fn render_response<W1: Write, W2: Write>(
    resp: &IpcResponse,
    json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) {
    if json {
        // Strict CLI-4: versioned JSON on stdout, diagnostics on stderr.
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::to_string(resp).unwrap_or_else(|_| "{}".to_string())
        );
        if let Some(ref err) = resp.error {
            let _ = writeln!(stderr, "error [{}]: {}", err.code, err.message);
        }
        return;
    }

    if resp.ok {
        if let Some(ref data) = resp.data {
            if data.get("preview").and_then(|v| v.as_bool()) == Some(true) {
                let _ = writeln!(
                    stderr,
                    "PREVIEW ONLY (no order sent; pass --confirm to execute)"
                );
            }
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
            );
        }
    } else if let Some(ref err) = resp.error {
        let _ = writeln!(
            stderr,
            "error [{}] (exit {}): {}",
            err.code, err.exit_code, err.message
        );
        if let Some(ref detail) = err.detail {
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(detail).unwrap_or_else(|_| detail.to_string())
            );
        }
    }
}
