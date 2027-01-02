//! Position differences an operator accepted, and whether the last exit was clean.

use super::positions::PositionMismatch;
use chrono::{DateTime, Utc};
use om_domain::TradingMode;
use om_storage::Ledger;
use std::collections::BTreeMap;

/// The map, the IST date it belongs to, and whether a save is still owed.
pub(crate) struct AcceptedDifferences {
    diffs: BTreeMap<String, i64>,
    date: String,
    dirty: bool,
}

impl AcceptedDifferences {
    /// Trusts today's differences only when the previous session marked a clean exit, then
    /// clears that mark. A failed clear refuses to start. Anything else is ignored.
    pub(crate) fn load_for_today(
        ledger: &mut Ledger,
        account_id: &str,
        mode: TradingMode,
        today_ist: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, String> {
        let loaded = ledger
            .load_accepted_position_diffs(account_id, mode, today_ist)
            .map_err(|e| format!("cannot load accepted position differences: {e}"))?;
        let diffs = if loaded.clean_exit {
            ledger
                .save_accepted_position_diffs(
                    account_id,
                    mode,
                    &loaded.diffs,
                    today_ist,
                    "session_active_clear_clean_sentinel",
                    now_utc,
                    false,
                )
                .map_err(|e| format!("cannot clear clean-shutdown accepted-diff sentinel: {e}"))?;
            loaded.diffs
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            diffs,
            date: today_ist.to_string(),
            dirty: false,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.diffs.len()
    }

    pub(crate) fn get(&self, instrument: &str) -> Option<&i64> {
        self.diffs.get(instrument)
    }

    pub(crate) fn as_map(&self) -> &BTreeMap<String, i64> {
        &self.diffs
    }

    /// Replaces the set after a resume that already saved it.
    pub(crate) fn replace(&mut self, diffs: BTreeMap<String, i64>, today_ist: String) {
        self.diffs = diffs;
        self.date = today_ist;
        self.dirty = false;
    }

    /// Drops acceptances from an earlier IST date. A non-empty drop still has to be saved.
    pub(crate) fn expire_to(&mut self, today_ist: &str) {
        if self.date != today_ist {
            if !self.diffs.is_empty() {
                self.diffs.clear();
                self.dirty = true;
            }
            self.date = today_ist.to_string();
        }
    }

    /// Keeps only differences that are still open with the same size.
    pub(crate) fn retain_open(&mut self, latest: &[PositionMismatch]) {
        let before = self.diffs.len();
        self.diffs.retain(|name, diff| {
            latest
                .iter()
                .any(|mismatch| mismatch.instrument == *name && mismatch.difference() == *diff)
        });
        if self.diffs.len() != before {
            self.dirty = true;
        }
    }

    /// Writes the set when a prune or a date change has not been saved yet.
    pub(crate) fn persist_if_unsaved(
        &mut self,
        ledger: &mut Ledger,
        account_id: &str,
        mode: TradingMode,
        now_utc: DateTime<Utc>,
    ) -> Result<(), om_storage::StorageError> {
        if !self.dirty {
            return Ok(());
        }
        ledger.save_accepted_position_diffs(
            account_id,
            mode,
            &self.diffs,
            &self.date,
            "reconciliation_pruned_resolved_diffs",
            now_utc,
            false,
        )?;
        self.dirty = false;
        Ok(())
    }

    /// Records a clean exit only when today's set is non-empty and every save has landed.
    pub(crate) fn save_clean_exit(
        &self,
        ledger: &mut Ledger,
        account_id: &str,
        mode: TradingMode,
        today_ist: &str,
        now_utc: DateTime<Utc>,
    ) {
        if self.dirty || self.diffs.is_empty() || self.date != today_ist {
            return;
        }
        let _ = ledger.save_accepted_position_diffs(
            account_id,
            mode,
            &self.diffs,
            today_ist,
            "clean_shutdown_accepted_diffs",
            now_utc,
            true,
        );
    }
}
