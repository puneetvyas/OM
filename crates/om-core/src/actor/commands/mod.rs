//! Answering one command from `tt` or the desktop app.
//!
//! Handlers return plain data or a [`CommandError`]; only this file knows the reply format.

mod account;
mod orders;
mod replay;
mod risk;

use super::broker_view::Interrupted;
use super::mailbox::Envelope;
use super::runtime::AccountRuntime;
use crate::exit_code::{exit_code_for_broker_error, exit_code_for_execution_error};
use om_broker::BrokerError;
use om_ipc::{exit_codes, IpcCommand, IpcResponse};
use om_risk::ExecutionError;
use om_storage::StorageError;
use serde_json::Value;
use std::time::Duration;

/// Longest an order may wait for the account's thread. After that its price and the operator's
/// intent are out of date, and `tt` may already have told them it timed out.
const ORDER_MAX_WAIT: Duration = Duration::from_secs(5);

type CommandResult = Result<Value, CommandError>;

/// A refused or failed command.
#[derive(Debug)]
struct CommandError {
    exit_code: u8,
    code: &'static str,
    message: String,
    detail: Option<Value>,
}

impl CommandError {
    fn new(exit_code: u8, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            code,
            message: message.into(),
            detail: None,
        }
    }

    fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    fn broker(code: &'static str, error: &BrokerError) -> Self {
        Self::new(exit_code_for_broker_error(error), code, error.to_string())
    }

    fn execution(code: &'static str, error: &ExecutionError) -> Self {
        Self::new(
            exit_code_for_execution_error(error),
            code,
            error.to_string(),
        )
    }
}

/// For reads a command cannot do without. Refusing is the only safe answer.
impl From<StorageError> for CommandError {
    fn from(error: StorageError) -> Self {
        Self::new(
            exit_codes::INFRA_ERROR,
            "LEDGER_READ_FAILED",
            error.to_string(),
        )
    }
}

impl From<Interrupted> for CommandError {
    fn from(_: Interrupted) -> Self {
        Self::new(
            exit_codes::BLOCKED,
            "HALT_REQUESTED",
            "a Halt was requested while this command was being prepared; nothing was sent",
        )
    }
}

impl AccountRuntime<'_> {
    pub(super) fn answer(&mut self, envelope: Envelope) {
        let waited = envelope.received.elapsed();
        let result = if envelope.command.sends_order_terms() && waited > ORDER_MAX_WAIT {
            Err(CommandError::new(
                exit_codes::INFRA_ERROR,
                "COMMAND_EXPIRED",
                format!(
                    "the command waited {} s for the account to be free; nothing was sent",
                    waited.as_secs()
                ),
            ))
        } else {
            self.run(envelope.command)
        };
        let id = envelope.request_id;
        let response = match result {
            Ok(data) => IpcResponse::ok(id, data),
            Err(e) => IpcResponse::err(id, e.exit_code, e.code, e.message, e.detail),
        };
        // The client may have given up waiting. The ledger still records what was done.
        let _ = envelope.reply.send(response);
    }

    fn run(&mut self, command: IpcCommand) -> CommandResult {
        match command {
            IpcCommand::SessionStatus { .. } => self.session_status(),
            IpcCommand::SessionLogout { .. } => self.session_logout(),
            IpcCommand::SessionPremarket { .. } => self.premarket(),
            IpcCommand::Doctor { .. } => self.doctor(),
            IpcCommand::Positions { .. } => self.positions(),
            IpcCommand::Holdings { .. } => self.holdings(),
            IpcCommand::Funds { .. } => self.funds(),
            IpcCommand::ReconcileNow { .. } => self.reconcile_now(),

            IpcCommand::OrderList {
                open_only, limit, ..
            } => self.list_orders(open_only, limit),
            IpcCommand::OrderShow { internal_id, .. } => self.show_order(internal_id),
            IpcCommand::OrderPlace(params) => self.place_order(*params),
            IpcCommand::OrderConfirmDraft {
                internal_id,
                confirm,
                override_note,
                ..
            } => self.confirm_draft(internal_id, confirm, override_note),
            IpcCommand::OrderModify(params) => self.modify_order(*params),
            IpcCommand::OrderCancel {
                internal_id,
                reason,
                confirm,
                ..
            } => self.cancel_order(internal_id, reason, confirm),

            IpcCommand::RiskStatus { .. } => self.risk_status(),
            IpcCommand::RiskHalt { note, .. } => self.manual_halt(note),
            IpcCommand::RiskResume { confirm, note, .. } => self.resume(confirm, &note),
            IpcCommand::RiskFlatten {
                confirm,
                note,
                symbols,
                bounded_limit_prices,
                ..
            } => self.flatten(confirm, note, symbols, bounded_limit_prices),

            IpcCommand::Ping
            | IpcCommand::InstrumentsSearch { .. }
            | IpcCommand::QuoteGet { .. }
            | IpcCommand::HistoryTicks { .. }
            | IpcCommand::HistoryCandles { .. }
            | IpcCommand::HistoryHealth => Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "UNSUPPORTED_ACTOR_COMMAND",
                "this command does not belong to an account",
            )),
        }
    }
}
