//! Commands and options, as `clap` reads them.

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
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
    after_help = "EXAMPLES:\n  tt doctor --json\n  tt quote NSE:INFY --depth\n  tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500.00\n  tt order buy NSE:INFY --qty 10 --type LIMIT --price 1500.00 --confirm --request-id req-001\n  tt risk lock --note \"Stepping away\"\n  tt risk unlock --confirm --note \"Back at desk\"\n  tt risk halt --note \"Manual emergency stop\"\n  tt risk flatten --confirm --note \"EOD close\"\n  tt backup create --out ~/om-backup.ombackup"
)]
pub struct Cli {
    /// Path to `om-core` Unix domain socket (default: `$OM_SOCKET`, then
    /// `$OM_HOME/core.sock`, then `~/.om/core.sock`, or `~/.om-demo/core.sock` with `OM_DEMO=1`).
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
    /// Create or verify authenticated-encrypted ledger backups (`SEC-3`).
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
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
    /// Start non-blocking OAuth login on `om-core`'s registered loopback callback port (`ACC-1`, `ADR-15`).
    /// Prints the CSRF-bound login URL immediately; check `tt session status` after browser redirect.
    Login {
        /// Seconds `om-core` waits in the background for the browser OAuth callback.
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
    },
    /// Run 7-point pre-market readiness evaluation (`ACC-3`).
    Premarket,
    /// Delete the stored broker session token from the OS secure store.
    Logout,
}

#[derive(Debug, Subcommand)]
pub enum BackupAction {
    /// Create an authenticated-encrypted backup of the ledger and signed audit anchor (`SEC-3`).
    Create {
        /// Destination file path for the encrypted `.ombackup` archive.
        #[arg(long)]
        out: PathBuf,
    },
    /// Decrypt and verify an encrypted backup archive (SQLite + full HMAC audit chain, `SEC-3`).
    Verify {
        /// Path to an encrypted `.ombackup` archive to verify.
        #[arg(long = "in")]
        input: PathBuf,
    },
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
    /// Explicitly resolve a prior-day open order absent from today's broker order book after
    /// verifying its true final fill quantity in Zerodha (`INT-4`).
    ResolveEod {
        internal_id: Uuid,
        /// Verified final cumulative filled quantity (`>= recorded filled_quantity`, `<= quantity`).
        #[arg(long)]
        filled: u64,
        /// Mandatory audit note citing broker/contract-note verification.
        #[arg(long)]
        note: String,
        /// Execute the resolution instead of printing a dry-run preview (`CLI-3`).
        #[arg(long, default_value_t = false)]
        confirm: bool,
    },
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
    /// Lock trading immediately: blocks new orders/edits while keeping Halt, Cancel, Flatten & reads active (`SEC-2`).
    Lock {
        #[arg(long)]
        note: Option<String>,
    },
    /// Unlock trading after idle or manual lock (requires `--confirm` and `--note`, `SEC-2`).
    Unlock {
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
