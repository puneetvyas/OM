//! Settling a modify whose reply the client never got (`ADR-30`).
//!
//! The client says which order version it sent the modify against. Only this command may tell it
//! that the modify is over: a reconciliation alone cannot, because the order may be missing from
//! the broker's list, or the modify may still be on its way to OM. A reconciliation with any fault
//! settles nothing, whichever order the fault is about.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use om_domain::Order;
use om_ipc::{exit_codes, replies::SettleModifyReply};
use serde_json::json;
use uuid::Uuid;

impl AccountRuntime<'_> {
    pub(super) fn settle_modify(&mut self, internal_id: Uuid, sent_version: u64) -> CommandResult {
        let before = self.own_order(internal_id)?;
        if sent_version > before.version {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "ORDER_VERSION_UNKNOWN",
                format!(
                    "order {internal_id} is at version {}, so no modify can have been sent against version {sent_version}",
                    before.version
                ),
            ));
        }
        self.reconcile_now()?;
        let mut order = self.own_order(internal_id)?;
        let report = &self.last_reconciliation;

        let (settled, message) = if order.state.is_terminal() {
            (
                true,
                "The order has ended, so the change can no longer apply.",
            )
        } else if report.had_fault {
            (
                false,
                "Something the broker sent could not be read or saved, so the outcome is still not known.",
            )
        } else if !report.open_orders_listed.contains(&internal_id) {
            (
                false,
                "The broker did not list this order, so the outcome is still not known.",
            )
        } else if order.in_flight.pending_replace.is_some() {
            (
                false,
                "The broker does not show the change yet. It may still apply.",
            )
        } else if order.version == sent_version {
            self.withdraw_modify(&mut order, sent_version)?;
            (
                true,
                "The change never reached OM. It was withdrawn and can no longer apply.",
            )
        } else {
            // The modify was saved before it was sent and is no longer pending, or it will be
            // refused because the order has changed since.
            (
                true,
                "The change is settled. These are the order's terms now.",
            )
        };
        Ok(json!(SettleModifyReply {
            settled,
            message: message.into(),
            order: json!(order),
        }))
    }

    /// Gives the order a new version, so a copy of the modify that arrives late is refused.
    fn withdraw_modify(
        &mut self,
        order: &mut Order,
        sent_version: u64,
    ) -> Result<(), CommandError> {
        let detail = json!({ "sent_version": sent_version }).to_string();
        let (state, now_utc) = (order.state, self.now().utc);
        self.ledger.save_order_transition(
            order,
            Some(state),
            "OperatorWithdrewModify",
            &detail,
            now_utc,
        )?;
        self.known_orders.record(order);
        Ok(())
    }
}
