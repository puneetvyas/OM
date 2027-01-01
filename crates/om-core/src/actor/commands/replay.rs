//! CLI-6. Compare immutable intent, then report the current outcome.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::ipc::{exit_codes, PlaceOrderParams};
use om_domain::{Order, OrderState};
use om_risk::{gate::original_placement, RiskEvaluationRequest};
use serde_json::json;

impl AccountRuntime<'_> {
    /// Answers a request ID that was used before, without placing anything.
    ///
    /// The exit code says what became of the first order. A script that sees 0 may assume its
    /// order reached the broker, so a draft, a blocked or an unresolved order must not return 0.
    pub(super) fn answer_repeat(
        &self,
        earlier: &Order,
        params: &PlaceOrderParams,
    ) -> CommandResult {
        let original = original_placement(&self.ledger, earlier.internal_id)?;
        if !original.is_some_and(|request| same_placement(&request, params)) {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "REQUEST_ID_REUSED",
                format!(
                    "this request ID already belongs to order {} with different terms; nothing was sent",
                    earlier.internal_id
                ),
            )
            .with_detail(json!({ "internal_id": earlier.internal_id, "order": earlier })));
        }
        let data = json!({
            "idempotent_replay": true,
            "internal_id": earlier.internal_id,
            "order": earlier,
        });
        let refused = |exit_code, code, message: &str| {
            Err(CommandError::new(exit_code, code, message).with_detail(data.clone()))
        };
        match earlier.state {
            OrderState::Draft => refused(
                exit_codes::BLOCKED,
                "RISK_WARN_CONFIRM_REQUIRED",
                "the first request was saved as a draft and still needs `tt order confirm-draft`",
            ),
            OrderState::Blocked => refused(
                exit_codes::BLOCKED,
                "RISK_BLOCKED",
                "the first request was blocked and never sent",
            ),
            OrderState::Submitting | OrderState::Unknown { .. } => refused(
                exit_codes::UNKNOWN_ORDER,
                "ORDER_UNKNOWN_AMBIGUOUS",
                "it is not yet known whether the broker accepted the first request",
            ),
            OrderState::NotFilled if earlier.broker_order_id.is_none() => refused(
                exit_codes::BROKER_REJECTED,
                "BROKER_REJECTED",
                "the broker did not accept the first request",
            ),
            OrderState::NotFilled
            | OrderState::RiskCheck
            | OrderState::Acknowledged
            | OrderState::PartiallyFilled
            | OrderState::Filled
            | OrderState::PartiallyCancelled => Ok(data),
        }
    }
}

// Confirmation flags and notes authorise a submission. They cannot change what was ordered.
fn same_placement(request: &RiskEvaluationRequest, params: &PlaceOrderParams) -> bool {
    request.account_id == params.account_id
        && request.mode == params.mode
        && request.request_id == params.request_id
        && request.exchange == params.exchange
        && request
            .tradingsymbol
            .trim()
            .eq_ignore_ascii_case(params.tradingsymbol.trim())
        && request.side == params.side
        && request.product == params.product
        && request.role == params.role
        && request.order_type == params.order_type
        && request.validity == params.validity
        && request.quantity == params.quantity
        && request.price == params.price
        && request.trigger_price == params.trigger_price
        && request.planned_stop_price == params.planned_stop_price
        && request.market_protection == params.effective_protection()
}
