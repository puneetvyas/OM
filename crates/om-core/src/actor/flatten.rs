//! Driving Flatten sessions to a flat account.
//!
//! The `tt risk flatten` command and the background tick both use [`AccountRuntime::advance_flattens`],
//! so a session behaves the same whoever moves it on, and after a restart.

use super::runtime::AccountRuntime;
use om_risk::{
    FlattenPricing, FlattenSession, FlattenStatus, FlattenSubmitSummary, FlattenTarget,
    FlattenTerms, StopControlError, StopSnapshot,
};
use std::time::Instant;

impl AccountRuntime<'_> {
    /// Halts the account, saves a Flatten session and takes it as far as it can go now. Returns
    /// the session as it then stands, with what the last submission did.
    pub(super) fn start_flatten(
        &mut self,
        target: FlattenTarget,
        pricing: FlattenPricing,
    ) -> Result<(FlattenSession, Option<FlattenSubmitSummary>), StopControlError> {
        let now = self.now();
        let mut session = FlattenSession::initiate(
            true,
            target,
            &mut self.executor,
            &mut self.ledger,
            StopSnapshot {
                last_known: &self.known_orders.to_vec(),
                positions: self.view.positions(),
                holdings: self.view.holdings(),
            },
            now.into(),
        )?;
        session.set_pricing(&mut self.ledger, pricing, now.utc)?;
        let id = session.flatten_id;
        self.flatten_sessions.push(session);
        self.flatten_error = None;

        // Cancels sent by the Halt may already be confirmed.
        self.absorb_broker_updates();
        let submitted = self
            .advance_flattens()
            .into_iter()
            .find(|s| s.flatten_id == id);
        // A close that filled at once shows in the next position read.
        self.absorb_broker_updates();
        self.advance_flattens();

        let session = self
            .flatten_sessions
            .iter()
            .find(|s| s.flatten_id == id)
            .cloned()
            .expect("sessions are removed only by forget_finished_flattens");
        self.forget_finished_flattens();
        Ok((session, submitted))
    }

    /// Moves every session on by one step: compare with fresh positions, close what is ready,
    /// send. Without fresh positions nothing is closed.
    pub(super) fn advance_flattens(&mut self) -> Vec<FlattenSubmitSummary> {
        if !self.executor.is_recovered() || self.halt_waiting() {
            return Vec::new();
        }
        if let Err(e) = self.read_positions() {
            self.flatten_error = Some(format!("waiting for positions: {e}"));
            self.flatten_steps.failed(Instant::now());
            return Vec::new();
        }
        self.flatten_error = None;
        self.flatten_steps.succeeded(Instant::now());
        let now = self.now();
        let snapshot = match self.snapshot(now) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                self.flatten_error = Some(format!("cannot read the ledger: {e}"));
                return Vec::new();
            }
        };

        let mut summaries = Vec::new();
        for session in &mut self.flatten_sessions {
            let step = session
                .reconcile_positions(
                    &mut self.executor,
                    &mut self.ledger,
                    self.view.positions(),
                    self.view.position_scope(),
                    now.into(),
                )
                .and_then(|status| {
                    if status == FlattenStatus::Completed {
                        return Ok(None);
                    }
                    session.refresh_barriers(&mut self.ledger, now.utc)?;
                    let pricing = session.pricing.clone();
                    session
                        .submit_ready_legs(
                            &mut self.executor,
                            &mut self.ledger,
                            self.view.positions(),
                            FlattenTerms {
                                state_provider: &snapshot,
                                config: self.config_mgr.active(),
                                pricing: &pricing,
                            },
                            now.into(),
                        )
                        .map(Some)
                });
            match step {
                Ok(summary) => summaries.extend(summary),
                Err(e) => self.flatten_error = Some(e.to_string()),
            }
        }
        self.dispatch_queue();
        summaries
    }

    pub(super) fn forget_finished_flattens(&mut self) {
        self.flatten_sessions
            .retain(|s| s.status == FlattenStatus::Active);
    }
}
