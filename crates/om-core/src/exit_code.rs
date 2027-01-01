//! Which `tt` exit code each kind of error becomes (`CLI-5`).

use om_broker::BrokerError;
use om_ipc::exit_codes;
use om_risk::{ExecutionError, StopControlError};

/// Maps a [`BrokerError`] to its deterministic `CLI-5` exit code.
pub fn exit_code_for_broker_error(err: &BrokerError) -> u8 {
    u8::try_from(err.cli_exit_code()).unwrap_or(exit_codes::INFRA_ERROR)
}

/// Maps an [`ExecutionError`] to its deterministic `CLI-5` exit code.
pub fn exit_code_for_execution_error(err: &ExecutionError) -> u8 {
    match err {
        ExecutionError::InvalidCommand(_)
        | ExecutionError::OrderNotFound(_)
        | ExecutionError::DraftNotConfirmable { .. } => exit_codes::INVALID_INPUT,
        ExecutionError::ModeAdapterMismatch { .. }
        | ExecutionError::AccountMismatch { .. }
        | ExecutionError::RecoveryRequired => exit_codes::BLOCKED,
        ExecutionError::RateCapacityExhausted { .. }
        | ExecutionError::RateLimit(_)
        | ExecutionError::Storage(_) => exit_codes::INFRA_ERROR,
        ExecutionError::AdmissionMismatch(_) | ExecutionError::Transition(_) => exit_codes::BLOCKED,
    }
}

/// Maps a [`StopControlError`] to its deterministic `CLI-5` exit code.
pub fn exit_code_for_stop_error(err: &StopControlError) -> u8 {
    match err {
        StopControlError::ConfirmationRequired { .. }
        | StopControlError::MissingOperatorNote
        | StopControlError::FlattenAlreadyCompleted { .. }
        | StopControlError::MissingBoundedLimitPrice { .. }
        | StopControlError::MissingBoundedLimitNote => exit_codes::INVALID_INPUT,
        StopControlError::LedgerIntegrityFailed | StopControlError::Transition(_) => {
            exit_codes::BLOCKED
        }
        StopControlError::WrongExecutor(e) | StopControlError::Execution(e) => {
            exit_code_for_execution_error(e)
        }
        StopControlError::Storage(_) => exit_codes::INFRA_ERROR,
    }
}
