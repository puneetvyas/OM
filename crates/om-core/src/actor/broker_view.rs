//! The account's last known positions, holdings and margins.

use crate::reconciler::{position_scope, ReconciledState};
use chrono::{DateTime, Utc};
use om_broker::{
    BrokerAdapter, BrokerError, FetchBatch, HoldingSnapshot, MarginsSnapshot, PositionEntry,
    PositionsFetchResult, PositionsSnapshot,
};
use om_risk::PositionSnapshotScope;

/// What the broker last said about this account.
///
/// A failed read never erases positions or holdings. Halt uses them to tell a protective stop from
/// an order that adds risk, and the loss check needs something to value. New orders are held to a
/// higher standard: they need a read that succeeded just now.
pub(super) struct BrokerView {
    positions: PositionsSnapshot,
    unsupported_positions: usize,
    positions_current: bool,
    holdings: Vec<HoldingSnapshot>,
    margins: Option<MarginsSnapshot>,
}

/// Result of reading everything an order decision needs.
#[derive(Debug, Default)]
pub(super) struct RefreshErrors {
    pub(super) positions: Option<BrokerError>,
    pub(super) holdings: Option<BrokerError>,
}

/// A Halt is waiting, so the remaining reads were skipped.
#[derive(Debug)]
pub(super) struct Interrupted;

impl BrokerView {
    pub(super) fn empty() -> Self {
        Self {
            positions: PositionsSnapshot {
                net: Vec::new(),
                day: Vec::new(),
                fetched_utc: Utc::now(),
            },
            unsupported_positions: 0,
            positions_current: false,
            holdings: Vec::new(),
            margins: None,
        }
    }

    pub(super) fn positions(&self) -> &[PositionEntry] {
        &self.positions.net
    }

    /// Whether the latest attempt to read positions succeeded.
    pub(super) fn positions_current(&self) -> bool {
        self.positions_current
    }

    pub(super) fn position_scope(&self) -> PositionSnapshotScope {
        position_scope(self.unsupported_positions)
    }

    pub(super) fn holdings(&self) -> &[HoldingSnapshot] {
        &self.holdings
    }

    pub(super) fn margins(&self) -> Option<&MarginsSnapshot> {
        self.margins.as_ref()
    }

    pub(super) fn replace_with(&mut self, state: ReconciledState) {
        self.positions = state.reading.positions;
        self.unsupported_positions = state.reading.unsupported_positions;
        self.positions_current = true;
        self.holdings = state.holdings;
        self.margins = state.margins;
    }

    pub(super) fn read_positions(
        &mut self,
        adapter: &dyn BrokerAdapter,
        now_utc: DateTime<Utc>,
    ) -> Result<PositionsFetchResult, BrokerError> {
        let result = adapter.fetch_positions(now_utc);
        self.positions_current = result.is_ok();
        let read = result?;
        self.positions = read.positions.clone();
        self.unsupported_positions = read.unsupported.len();
        Ok(read)
    }

    pub(super) fn read_holdings(
        &mut self,
        adapter: &dyn BrokerAdapter,
    ) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        let read = adapter.fetch_holdings()?;
        self.holdings = read.items.clone();
        Ok(read)
    }

    /// Unlike positions, an old margin figure is never useful: it can only permit too much.
    pub(super) fn read_margins(
        &mut self,
        adapter: &dyn BrokerAdapter,
        now_utc: DateTime<Utc>,
    ) -> Result<MarginsSnapshot, BrokerError> {
        self.margins = None;
        let margins = adapter.fetch_margins(now_utc)?;
        self.margins = Some(margins.clone());
        Ok(margins)
    }

    /// Reads everything, checking before each read whether a Halt is waiting.
    pub(super) fn refresh(
        &mut self,
        adapter: &dyn BrokerAdapter,
        now_utc: DateTime<Utc>,
        halt_waiting: impl Fn() -> bool,
    ) -> Result<RefreshErrors, Interrupted> {
        let proceed = || {
            if halt_waiting() {
                Err(Interrupted)
            } else {
                Ok(())
            }
        };
        proceed()?;
        let positions = self.read_positions(adapter, now_utc).err();
        proceed()?;
        let holdings = self.read_holdings(adapter).err();
        proceed()?;
        // A failure leaves margins empty, which the Risk Gate already refuses for new risk.
        let _ = self.read_margins(adapter, now_utc);
        proceed()?;
        Ok(RefreshErrors {
            positions,
            holdings,
        })
    }
}
