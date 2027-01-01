//! Startup recovery for one account (`docs/RECOVERY-MATRIX.md`).

use super::{FlattenSession, StopControlError};
use crate::execution::{AccountExecutor, ExecutionStateProvider, OrderRecovery};
use chrono::{DateTime, Utc};
use om_domain::OmConfig;
use om_storage::Ledger;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecovery {
    pub orders: OrderRecovery,
    /// Unfinished Flatten sessions, already compared with the recovered orders. Legs that are
    /// `Ready` can be resubmitted; `Submitted` legs must be reconciled first.
    pub flatten_sessions: Vec<FlattenSession>,
}

/// Rebuilds an account's work after a restart. Sends nothing to the broker.
///
/// The executor accepts orders only after every step here has succeeded. If one fails, it refuses
/// them until a retry succeeds; cancels and Halt keep working. A retry does not list again what the
/// failed attempt already queued or closed, so read the current state from the ledger.
///
/// Orders are recovered first, because a Flatten leg takes its phase from its close order.
pub fn recover_account(
    executor: &mut AccountExecutor<'_>,
    ledger: &mut Ledger,
    state_provider: &dyn ExecutionStateProvider,
    config: &OmConfig,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> Result<AccountRecovery, StopControlError> {
    executor.set_recovered(false);
    let orders = executor.recover_orders(ledger, state_provider, config, now_utc, now_mono)?;
    let mode = executor.mode();
    let mut flatten_sessions = FlattenSession::load_active(ledger, executor.account_id())?;
    flatten_sessions.retain(|s| s.mode == mode);
    for session in &mut flatten_sessions {
        session.sync_with_ledger(executor, ledger, now_utc)?;
    }
    executor.set_recovered(true);
    Ok(AccountRecovery {
        orders,
        flatten_sessions,
    })
}
