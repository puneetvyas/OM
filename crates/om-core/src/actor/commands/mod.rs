//! Answering one command from `tt` or the desktop app.
//!
//! Handlers return plain data or a [`CommandError`]; only this file knows the reply format.

mod account;
mod orders;
mod prior_day;
mod replay;
mod risk;
mod settle_modify;

use super::broker_view::Interrupted;
use super::mailbox::{Envelope, InternalAuditEvent};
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
    pub(super) fn handle_internal(&mut self, event: InternalAuditEvent) {
        let now = self.now().utc;
        match event {
            InternalAuditEvent::BackupCreated { path, reply } => {
                let payload = serde_json::json!({
                    "account_id": self.cfg.account_id,
                    "mode": self.cfg.mode,
                    "path": path,
                })
                .to_string();
                let res = self
                    .ledger
                    .record_operator_event("LEDGER_BACKUP_CREATED", &payload, now)
                    .map(|outcome| format!("{outcome:?}"))
                    .map_err(|e| {
                        self.warn(format!("cannot audit ledger backup: {e}"));
                        e.to_string()
                    });
                let _ = reply.send(res);
            }
            InternalAuditEvent::SessionLoggedIn {
                user_id,
                session_state,
            } => {
                let payload = serde_json::json!({
                    "account_id": self.cfg.account_id,
                    "mode": self.cfg.mode,
                    "user_id": user_id,
                    "session_state": session_state,
                })
                .to_string();
                if let Err(e) =
                    self.ledger
                        .record_operator_event("SESSION_LOGGED_IN", &payload, now)
                {
                    self.warn(format!("cannot audit session login: {e}"));
                }
            }
            InternalAuditEvent::SessionLoggedOut => {
                let payload = serde_json::json!({
                    "account_id": self.cfg.account_id,
                    "mode": self.cfg.mode,
                    "logged_out": true,
                })
                .to_string();
                if let Err(e) =
                    self.ledger
                        .record_operator_event("SESSION_LOGGED_OUT", &payload, now)
                {
                    self.warn(format!("cannot audit session logout: {e}"));
                }
            }
        }
    }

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
            IpcCommand::SessionPremarket { .. } => self.premarket(),
            IpcCommand::Doctor { .. } => self.doctor(),
            IpcCommand::BackupCreate { out_path, .. } => self.create_backup(&out_path),
            IpcCommand::BackupVerify { path, .. } => self.verify_backup(&path),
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
            IpcCommand::OrderSettleModify {
                internal_id,
                sent_version,
                ..
            } => self.settle_modify(internal_id, sent_version),
            IpcCommand::OrderResolvePriorDay {
                internal_id,
                final_filled_qty,
                confirm,
                note,
                ..
            } => self.resolve_prior_day_order(internal_id, final_filled_qty, confirm, &note),

            IpcCommand::RiskStatus { .. } => self.risk_status(),
            IpcCommand::RiskHalt { note, .. } => self.manual_halt(note),
            IpcCommand::RiskResume { confirm, note, .. } => self.resume(confirm, &note),
            IpcCommand::RiskLock { note, .. } => self.lock_trading(note),
            IpcCommand::RiskUnlock { confirm, note, .. } => self.unlock_trading(confirm, &note),
            IpcCommand::RiskFlatten {
                confirm,
                note,
                symbols,
                bounded_limit_prices,
                ..
            } => self.flatten(confirm, note, symbols, bounded_limit_prices),

            // `actor/off_thread` answers the first two; the rest are not about an account.
            IpcCommand::SessionLogin { .. }
            | IpcCommand::SessionLogout { .. }
            | IpcCommand::Ping
            | IpcCommand::InstrumentsSearch { .. }
            | IpcCommand::QuoteGet { .. }
            | IpcCommand::QuotesBatch { .. }
            | IpcCommand::HistoryTicks { .. }
            | IpcCommand::HistoryCandles { .. }
            | IpcCommand::HistoryHealth => Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "UNSUPPORTED_ACTOR_COMMAND",
                "this command is not answered by an account's thread",
            )),
        }
    }
}
