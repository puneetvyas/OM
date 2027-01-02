//! Turning a parsed command line into a request for the daemon.

use crate::args::{
    BackupAction, Cli, Commands, HistoryAction, InstrumentsAction, OrderAction, OrderPlaceArgs,
    RiskActionCmd, SessionAction,
};
use crate::parse::{
    parse_bounded_limit_entries, parse_exchange, parse_exchange_symbol, parse_interval,
    parse_opt_price, parse_order_type, parse_product, parse_role, parse_validity,
};
use om_domain::{MarketProtection, OrderType, Side, TradingMode};
use om_ipc::{location, IpcCommand, ModifyOrderParams, PlaceOrderParams};
use std::path::PathBuf;
use uuid::Uuid;

/// Finds the daemon's socket the same way the daemon does.
pub fn resolve_socket_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    location::socket(location::environment, explicit)
}

/// Resolves the target account ID.
pub fn resolve_account_id(explicit: Option<String>) -> String {
    explicit
        .or_else(|| location::environment("OM_ACCOUNT_ID"))
        .unwrap_or_else(|| "PAPER-DEFAULT".to_string())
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
            SessionAction::Login { timeout_secs } => IpcCommand::SessionLogin {
                account_id,
                mode,
                timeout_secs: *timeout_secs,
            },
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
                expiry: None,
                strike: None,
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
                expected_version: None,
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
            OrderAction::ResolveEod {
                internal_id,
                filled,
                note,
                confirm,
            } => IpcCommand::OrderResolvePriorDay {
                account_id,
                mode,
                internal_id: *internal_id,
                final_filled_qty: *filled,
                confirm: *confirm,
                note: note.clone(),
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
            RiskActionCmd::Lock { note } => IpcCommand::RiskLock {
                account_id,
                mode,
                note: note.clone(),
            },
            RiskActionCmd::Unlock { note, confirm } => IpcCommand::RiskUnlock {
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
        Commands::Backup { action } => match action {
            BackupAction::Create { out } => IpcCommand::BackupCreate {
                account_id,
                mode,
                out_path: resolve_client_path(out)?.display().to_string(),
            },
            BackupAction::Verify { input } => IpcCommand::BackupVerify {
                account_id,
                mode,
                path: resolve_client_path(input)?.display().to_string(),
            },
        },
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
                include_incomplete: false,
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

pub(crate) fn order_request_id(cmd: &IpcCommand) -> Option<&str> {
    match cmd {
        IpcCommand::OrderPlace(p) => p.request_id.as_deref(),
        _ => None,
    }
}

/// Resolves a client-supplied path against the caller's working directory so relative paths never
/// accidentally resolve against `om-core`'s working directory.
fn resolve_client_path(path: &std::path::Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|e| format!("cannot resolve current working directory for backup path: {e}"))?;
    Ok(cwd.join(path))
}
