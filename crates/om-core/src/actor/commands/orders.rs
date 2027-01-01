//! Placing, confirming, modifying, cancelling and listing orders.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::clock::Now;
use om_broker::{MarginQuery, SubscriptionPriority};
use om_domain::{
    Exchange, Money, Order, OrderEvent, OrderSource, OrderState, Price, Product, Side, Validity,
};
use om_ipc::{exit_codes, ModifyOrderParams, PlaceOrderParams};
use om_risk::{
    ExecutionCommand, ExecutionEvent, ExecutionStateProvider, InstrumentMeta, ReplaceOrderCommand,
    ReplaceOutcome, RiskAction, RiskEvaluationRequest, RiskEvaluationResult, RiskGate,
    RiskOverrides, SubmissionReceipt,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use uuid::Uuid;

const MAX_LISTED_ORDERS: usize = 1_000;

impl AccountRuntime<'_> {
    // --- Queries ---

    pub(super) fn list_orders(&mut self, open_only: bool, limit: usize) -> CommandResult {
        self.absorb_broker_updates();
        let orders = if open_only {
            self.ledger
                .load_open_orders(&self.cfg.account_id, self.cfg.mode)?
        } else {
            self.ledger.list_orders_for_account(
                &self.cfg.account_id,
                self.cfg.mode,
                limit.min(MAX_LISTED_ORDERS),
            )?
        };
        Ok(json!({
            "account_id": self.cfg.account_id,
            "mode": self.cfg.mode,
            "open_only": open_only,
            "count": orders.len(),
            "orders": orders,
        }))
    }

    pub(super) fn show_order(&mut self, internal_id: Uuid) -> CommandResult {
        self.absorb_broker_updates();
        Ok(json!({ "order": self.own_order(internal_id)? }))
    }

    fn own_order(&self, internal_id: Uuid) -> Result<Order, CommandError> {
        self.ledger
            .find_by_internal_id(internal_id)?
            .filter(|o| o.account_id == self.cfg.account_id && o.mode == self.cfg.mode)
            .ok_or_else(|| {
                CommandError::new(
                    exit_codes::INVALID_INPUT,
                    "ORDER_NOT_FOUND",
                    format!(
                        "order {internal_id} not found for account {}",
                        self.cfg.account_id
                    ),
                )
            })
    }

    // --- Place ---

    pub(super) fn place_order(&mut self, params: PlaceOrderParams) -> CommandResult {
        if let (true, Some(request_id)) = (params.confirm, &params.request_id) {
            let earlier = self
                .ledger
                .find_by_request_id(&self.cfg.account_id, request_id)?;
            if let Some(earlier) = earlier {
                return self.answer_repeat(&earlier, &params);
            }
        }
        if params.confirm {
            self.ensure_trading_unlocked()?;
        }

        let (token, contract) = self.contract(params.exchange, &params.tradingsymbol)?;
        self.hub.subscribe(
            params.exchange,
            &params.tradingsymbol,
            SubscriptionPriority::OpenPositionOrOrder,
        );
        self.refresh_for_order(params.product, params.side)?;
        let now = self.now();
        let contract = self.known_or_closing_contract(
            contract,
            params.exchange,
            &params.tradingsymbol,
            params.product,
            params.side,
            params.quantity,
        )?;
        let snapshot = self.snapshot(now)?;
        let market =
            snapshot.market_snapshot(params.exchange, &params.tradingsymbol, now.utc, now.mono);

        let market_protection = params.effective_protection();
        let reference_price = params.price.or(params.trigger_price).or(market.last_price);
        let estimated_order_margin = self.estimate_margin(
            params.exchange,
            &params.tradingsymbol,
            params.side,
            params.product,
            params.quantity,
            reference_price,
        );
        let request = RiskEvaluationRequest {
            internal_id: Uuid::now_v7(),
            request_id: params.request_id.clone(),
            account_id: self.cfg.account_id.clone(),
            mode: self.cfg.mode,
            source: OrderSource::Cli,
            role: params.role,
            exchange: params.exchange,
            tradingsymbol: params.tradingsymbol.clone(),
            instrument_token: token,
            underlying: contract.underlying,
            is_option: contract.is_option,
            contract_multiplier: contract.contract_multiplier,
            side: params.side,
            product: params.product,
            order_type: params.order_type,
            validity: params.validity,
            quantity: params.quantity,
            price: params.price,
            trigger_price: params.trigger_price,
            planned_stop_price: params.planned_stop_price,
            market_protection,
            estimated_order_margin,
            action: RiskAction::NewOrder,
            overrides: overrides(params.confirm_warnings, params.override_note),
            now_utc: now.utc,
        };
        if params.confirm {
            return self.submit_and_send(ExecutionCommand::Place(Box::new(request)), now);
        }

        let evaluation = RiskGate::evaluate(
            &request,
            &snapshot.portfolio_snapshot(now.utc),
            &market,
            self.config_mgr.active(),
        );
        Ok(json!({
            "preview": true,
            "confirm_required": true,
            "mode": self.cfg.mode,
            "exchange": request.exchange,
            "tradingsymbol": request.tradingsymbol,
            "side": request.side,
            "product": request.product,
            "order_type": request.order_type,
            "quantity": request.quantity,
            "price": request.price,
            "trigger_price": request.trigger_price,
            "market_protection": market_protection,
            "last_price": market.last_price,
            "tick_freshness": market.tick_freshness,
            "estimated_order_margin": estimated_order_margin,
            "risk_outcome": evaluation.outcome,
            "is_strictly_risk_reducing": evaluation.is_strictly_risk_reducing,
            "summary": evaluation.summary_reason(),
            "rules": evaluation.rules,
        }))
    }

    // --- Confirm a draft ---

    pub(super) fn confirm_draft(
        &mut self,
        internal_id: Uuid,
        confirm: bool,
        note: Option<String>,
    ) -> CommandResult {
        let draft = self.own_order(internal_id)?;
        self.hub.subscribe(
            draft.exchange,
            &draft.tradingsymbol,
            SubscriptionPriority::OpenPositionOrOrder,
        );
        self.refresh_for_order(draft.product, draft.side)?;
        let now = self.now();
        let snapshot = self.snapshot(now)?;
        let preview = self
            .executor
            .preview_draft(
                &self.ledger,
                internal_id,
                &snapshot,
                self.config_mgr.active(),
                now.utc,
                now.mono,
            )
            .map_err(|e| CommandError::execution("DRAFT_NOT_CONFIRMABLE", &e))?;
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "confirm_draft",
                "confirm_required": true,
                "draft_order": preview.order,
                "override_note": note,
                "risk_outcome": preview.evaluation.outcome,
                "summary": preview.evaluation.summary_reason(),
                "rules": preview.evaluation.rules,
                "new_warnings": preview.new_warnings,
            }));
        }
        self.ensure_trading_unlocked()?;
        // The operator can only have accepted warnings they were shown. With new ones, accept
        // none: the gate then saves the full list and asks again.
        let accept = preview.new_warnings.is_empty();
        let command = ExecutionCommand::ConfirmWarningDraft {
            internal_id,
            overrides: overrides(accept, note),
            now_utc: now.utc,
        };
        self.submit_and_send(command, now)
    }

    // --- Modify ---

    pub(super) fn modify_order(&mut self, params: ModifyOrderParams) -> CommandResult {
        let order = self.own_order(params.internal_id)?;
        let order_type = params.new_order_type.unwrap_or(order.order_type);
        let validity = params.new_validity.unwrap_or(order.validity);
        let quantity = params.new_quantity.unwrap_or(order.quantity);
        let price = params.new_price.or(order.price);
        let trigger_price = params.new_trigger_price.or(order.trigger_price);
        let market_protection = params.new_market_protection.or(order.market_protection);
        if !params.confirm {
            return Ok(json!({
                "preview": true,
                "action": "modify",
                "confirm_required": true,
                "internal_id": order.internal_id,
                "current": order,
                "proposed": {
                    "order_type": order_type,
                    "validity": validity,
                    "quantity": quantity,
                    "price": price,
                    "trigger_price": trigger_price,
                    "market_protection": market_protection,
                },
            }));
        }
        self.ensure_trading_unlocked()?;

        let (_, contract) = self.contract(order.exchange, &order.tradingsymbol)?;
        self.refresh_for_order(order.product, order.side)?;
        let now = self.now();
        let new_remaining = quantity.saturating_sub(order.filled_quantity);
        let contract = self.known_or_closing_contract(
            contract,
            order.exchange,
            &order.tradingsymbol,
            order.product,
            order.side,
            new_remaining,
        )?;
        let last_price = self
            .hub
            .risk_market_snapshot(order.exchange, &order.tradingsymbol, now.utc, now.mono)
            .last_price;
        let old_price = order.price.or(order.trigger_price).or(last_price);
        let old_remaining = order.max_remaining_quantity();
        let margin = |quantity, price| {
            self.estimate_margin(
                order.exchange,
                &order.tradingsymbol,
                order.side,
                order.product,
                quantity,
                price,
            )
        };
        let command = ReplaceOrderCommand {
            internal_id: order.internal_id,
            estimated_new_margin: margin(new_remaining, price.or(trigger_price).or(last_price)),
            // Zero credit if unknown: the modify is then judged as if it were a new order.
            existing_reserved_margin: margin(old_remaining, old_price).unwrap_or(Money::ZERO),
            existing_reserved_exposure: Money::new(
                old_price.map_or(Decimal::ZERO, |p| p.as_decimal())
                    * Decimal::from(old_remaining)
                    * contract.contract_multiplier,
            ),
            underlying: contract.underlying,
            is_option: contract.is_option,
            contract_multiplier: contract.contract_multiplier,
            new_order_type: order_type,
            new_validity: validity,
            new_quantity: quantity,
            new_price: price,
            new_trigger_price: trigger_price,
            new_market_protection: market_protection,
            overrides: overrides(params.confirm_warnings, params.override_note),
            now_utc: now.utc,
        };
        self.give_way_to_halt()?;
        let receipt = self
            .submit(ExecutionCommand::Replace(Box::new(command)), now)
            .map_err(|e| CommandError::execution("MODIFY_FAILED", &e))?;
        match receipt {
            SubmissionReceipt::ReplaceCompleted {
                internal_id,
                order,
                evaluation,
                outcome,
                ledger_error,
            } => {
                self.known_orders.record(&order);
                let detail = json!({
                    "internal_id": internal_id,
                    "order": order,
                    "ledger_error": ledger_error,
                });
                match outcome {
                    ReplaceOutcome::Accepted => Ok(json!({
                        "status": "replace_accepted",
                        "internal_id": internal_id,
                        "order": order,
                        "risk_outcome": evaluation.outcome,
                        "ledger_error": ledger_error,
                    })),
                    ReplaceOutcome::Rejected { error } => Err(CommandError::new(
                        exit_codes::BROKER_REJECTED,
                        "REPLACE_REJECTED",
                        error,
                    )
                    .with_detail(detail)),
                    ReplaceOutcome::Ambiguous { error } => Err(CommandError::new(
                        exit_codes::UNKNOWN_ORDER,
                        "REPLACE_AMBIGUOUS",
                        error,
                    )
                    .with_detail(detail)),
                }
            }
            other => self.explain_unsent(other),
        }
    }

    // --- Cancel ---

    pub(super) fn cancel_order(
        &mut self,
        internal_id: Uuid,
        reason: String,
        confirm: bool,
    ) -> CommandResult {
        let order = self.own_order(internal_id)?;
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "cancel",
                "confirm_required": true,
                "order": order,
                "reason": reason,
            }));
        }
        let receipt = self
            .cancel(internal_id, reason)
            .map_err(|e| CommandError::execution("CANCEL_FAILED", &e))?;
        match receipt {
            SubmissionReceipt::Withdrawn { internal_id, order } => Ok(json!({
                "status": "withdrawn",
                "internal_id": internal_id,
                "order": order,
            })),
            SubmissionReceipt::CancelCompleted {
                internal_id,
                order,
                result,
            } => {
                self.absorb_broker_updates();
                match result.broker_error {
                    Some(error) if !result.broker_accepted => Err(CommandError::new(
                        exit_codes::INFRA_ERROR,
                        "CANCEL_BROKER_FAILED",
                        error,
                    )
                    .with_detail(json!({ "internal_id": internal_id, "order": order }))),
                    _ => Ok(json!({
                        "status": "cancel_submitted",
                        "internal_id": internal_id,
                        "resent": result.resent,
                        "broker_accepted": result.broker_accepted,
                        "order": order,
                        "ledger_errors": result.ledger_errors,
                        "anchor_warnings": result.anchor_warnings,
                    })),
                }
            }
            other => Err(unexpected(&other)),
        }
    }

    // --- Explicit operator resolution for unverified prior-day Day orders (`C1-6`, `X1-1`) ---

    pub(super) fn resolve_prior_day_order(
        &mut self,
        internal_id: Uuid,
        final_filled_qty: u64,
        confirm: bool,
        note: &str,
    ) -> CommandResult {
        if note.trim().is_empty() {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "RESOLVE_NOTE_REQUIRED",
                "resolving a prior-day order requires a non-empty --note citing broker verification",
            ));
        }
        let mut order = self.own_order(internal_id)?;
        if order.validity != Validity::Day {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "ORDER_NOT_DAY_VALIDITY",
                format!(
                    "order {internal_id} has validity {:?}; only Day orders can be resolved via resolve-eod",
                    order.validity
                ),
            ));
        }
        if !matches!(
            order.state,
            OrderState::Acknowledged | OrderState::PartiallyFilled
        ) {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "ORDER_NOT_ELIGIBLE",
                format!(
                    "order {internal_id} is in state {:?}; only open Acknowledged/PartiallyFilled prior-day orders can be resolved via resolve-eod",
                    order.state
                ),
            ));
        }
        if !self
            .last_reconciliation
            .unverified_prior_day_orders
            .contains(&internal_id)
        {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "RECONCILE_REQUIRED",
                format!(
                    "order {internal_id} was not flagged as an absent prior-day order by the latest reconciliation; run `tt reconcile` first"
                ),
            ));
        }
        let now = self.now();
        let ist = om_broker::ist_offset();
        let order_ist_date = order
            .submitted_utc
            .unwrap_or(order.created_utc)
            .with_timezone(&ist)
            .date_naive();
        let today_ist_date = now.utc.with_timezone(&ist).date_naive();
        if order_ist_date >= today_ist_date {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "ORDER_NOT_PRIOR_DAY",
                format!(
                    "order {internal_id} belongs to IST date {order_ist_date} (today is {today_ist_date}); use cancel or reconcile instead"
                ),
            ));
        }
        if final_filled_qty < order.filled_quantity || final_filled_qty > order.quantity {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "INVALID_FINAL_FILLED_QTY",
                format!(
                    "final_filled_qty ({final_filled_qty}) must be between already recorded filled_quantity ({}) and order quantity ({})",
                    order.filled_quantity, order.quantity
                ),
            ));
        }

        let target_state = if final_filled_qty == 0 {
            OrderState::NotFilled
        } else if final_filled_qty == order.quantity {
            OrderState::Filled
        } else {
            OrderState::PartiallyCancelled
        };
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "resolve_prior_day_order",
                "confirm_required": true,
                "order": order,
                "order_ist_date": order_ist_date.to_string(),
                "final_filled_qty": final_filled_qty,
                "target_state": target_state,
                "note": note,
            }));
        }

        // Revalidate live broker absence right before committing so a working order listed by the
        // broker — or obscured by unparseable/unsupported broker rows — can NEVER be closed
        // locally and removed from exposure (`C2-6`, `C3-3`, `X2-1`).
        let broker_orders = self
            .adapter
            .fetch_orders()
            .map_err(|e| CommandError::broker("BROKER_REVALIDATE_FAILED", &e))?;
        if !broker_orders.unsupported.is_empty() {
            return Err(CommandError::new(
                exit_codes::BLOCKED,
                "BROKER_ORDERS_INCOMPLETE",
                format!(
                    "broker order list contains {} unsupported/unparseable row(s), so absence of order {} cannot be proven; resolve only once broker order book is complete",
                    broker_orders.unsupported.len(),
                    internal_id
                ),
            ));
        }
        if let Some(ref bid) = order.broker_order_id {
            if broker_orders
                .items
                .iter()
                .any(|b| b.broker_order_id == *bid)
            {
                return Err(CommandError::new(
                    exit_codes::BLOCKED,
                    "ORDER_STILL_ON_BROKER",
                    format!(
                        "broker still lists order {bid} for {internal_id}; run `tt reconcile` instead of resolve-eod"
                    ),
                ));
            }
        }

        let from_state = order.state;
        let previous_filled = order.filled_quantity;
        let broker_id = order
            .broker_order_id
            .clone()
            .unwrap_or_else(|| format!("PRIOR-DAY-{internal_id}"));
        let event = if final_filled_qty == 0 {
            OrderEvent::ClosedZeroFill {
                broker_order_id: order.broker_order_id.clone(),
                plain_reason: format!("Operator verified prior-day zero-fill expiry: {note}"),
                raw_reason: Some(note.to_string()),
            }
        } else if final_filled_qty == order.quantity {
            OrderEvent::TradeFill {
                broker_order_id: broker_id.clone(),
                cumulative_filled: final_filled_qty,
            }
        } else {
            OrderEvent::ClosedPartialCancelled {
                broker_order_id: broker_id.clone(),
                cumulative_filled: final_filled_qty,
                reason: format!(
                    "Operator verified prior-day partial fill ({final_filled_qty}/{}): {note}",
                    order.quantity
                ),
            }
        };
        order.apply(event, now.utc).map_err(|e| {
            CommandError::new(
                exit_codes::INFRA_ERROR,
                "ORDER_RESOLVE_FAILED",
                format!("cannot apply prior-day resolution: {e}"),
            )
        })?;
        let detail = json!({
            "operator_note": note,
            "order_ist_date": order_ist_date.to_string(),
            "previous_filled_quantity": previous_filled,
            "final_filled_qty": final_filled_qty,
            "broker_order_id": broker_id,
            "resolved_state": order.state.as_db_str(),
        })
        .to_string();
        let outcome = self.ledger.save_order_transition(
            &mut order,
            Some(from_state),
            "OperatorResolvePriorDay",
            &detail,
            now.utc,
        )?;
        self.known_orders.record(&order);
        self.last_reconciliation
            .unverified_prior_day_orders
            .retain(|id| *id != internal_id);
        let symbol_still_held = self
            .ledger
            .load_open_orders(&self.cfg.account_id, self.cfg.mode)
            .map(|open| {
                open.iter().any(|o| {
                    o.exchange == order.exchange
                        && o.tradingsymbol.eq_ignore_ascii_case(&order.tradingsymbol)
                        && (matches!(o.state, OrderState::Unknown { .. })
                            || self
                                .last_reconciliation
                                .unverified_prior_day_orders
                                .contains(&o.internal_id))
                })
            })
            .unwrap_or(true);
        if !symbol_still_held {
            self.held_unknown_symbols.retain(|(ex, sym)| {
                !(*ex == order.exchange && sym.eq_ignore_ascii_case(&order.tradingsymbol))
            });
        }
        Ok(json!({
            "resolved": true,
            "internal_id": internal_id,
            "previous_state": from_state,
            "resolved_state": order.state,
            "final_filled_qty": final_filled_qty,
            "note": note,
            "order": order,
            "write_outcome": format!("{outcome:?}"),
        }))
    }

    // --- Shared steps ---

    fn give_way_to_halt(&self) -> Result<(), CommandError> {
        if self.halt_waiting() {
            Err(crate::actor::broker_view::Interrupted.into())
        } else {
            Ok(())
        }
    }

    /// Reads positions, holdings and margins. An order judged on old positions could reverse one
    /// that has since been closed, so a failed read refuses the order.
    fn refresh_for_order(&mut self, product: Product, side: Side) -> Result<(), CommandError> {
        let mailbox = self.mailbox();
        let now_utc = self.now().utc;
        let errors = self
            .view
            .refresh(self.adapter, now_utc, || mailbox.halt_waiting())?;
        if let Some(e) = errors.positions {
            return Err(CommandError::new(
                exit_codes::INFRA_ERROR,
                "BROKER_POSITIONS_UNAVAILABLE",
                format!("nothing was sent because positions could not be read: {e}"),
            ));
        }
        self.positions_were_read();
        match errors.holdings {
            Some(e) if product == Product::CNC && side == Side::Sell => Err(CommandError::new(
                exit_codes::INFRA_ERROR,
                "BROKER_HOLDINGS_UNAVAILABLE",
                format!("nothing was sent because holdings could not be read: {e}"),
            )),
            _ => Ok(()),
        }
    }

    /// Token and contract facts for an instrument in today's master.
    fn contract(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
    ) -> Result<(u64, Option<InstrumentMeta>), CommandError> {
        let master = self.hub.instruments();
        let instrument = master.by_symbol(exchange, tradingsymbol).ok_or_else(|| {
            CommandError::new(
                exit_codes::INVALID_INPUT,
                "UNKNOWN_INSTRUMENT",
                format!("{exchange:?}:{tradingsymbol} is not in today's instrument list"),
            )
        })?;
        Ok((
            instrument.instrument_token,
            master.meta(exchange, tradingsymbol),
        ))
    }

    /// Refuses a contract whose size is unknown, unless the order only closes a position: its
    /// exposure cannot be calculated, but closing can only lower it.
    fn known_or_closing_contract(
        &self,
        contract: Option<InstrumentMeta>,
        exchange: Exchange,
        tradingsymbol: &str,
        product: Product,
        side: Side,
        quantity: u64,
    ) -> Result<InstrumentMeta, CommandError> {
        if let Some(contract) = contract {
            return Ok(contract);
        }
        let held: i64 = self
            .view
            .positions()
            .iter()
            .filter(|p| {
                p.exchange == exchange
                    && p.product == product
                    && p.tradingsymbol.eq_ignore_ascii_case(tradingsymbol)
            })
            .map(|p| p.quantity)
            .sum();
        let closes = match side {
            Side::Buy => held < 0,
            Side::Sell => held > 0,
        } && quantity <= held.unsigned_abs();
        if !closes {
            return Err(CommandError::new(
                exit_codes::BLOCKED,
                "CONTRACT_SIZE_UNKNOWN",
                format!(
                    "OM does not know the contract size of {exchange:?}:{tradingsymbol}, so it cannot judge the risk"
                ),
            ));
        }
        Ok(InstrumentMeta {
            underlying: tradingsymbol.to_string(),
            is_option: false,
            contract_multiplier: Decimal::ONE,
            tick_size: self
                .hub
                .find_instrument(exchange, tradingsymbol)
                .map_or(Decimal::ZERO, |i| i.tick_size),
        })
    }

    fn estimate_margin(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        side: Side,
        product: Product,
        quantity: u64,
        reference_price: Option<Price>,
    ) -> Option<Money> {
        self.adapter.estimate_margin(&MarginQuery {
            exchange,
            tradingsymbol,
            side,
            product,
            quantity,
            reference_price: reference_price?,
        })
    }

    /// Admits an order, sends it if there is rate capacity, and reports what happened to it.
    fn submit_and_send(&mut self, command: ExecutionCommand, now: Now) -> CommandResult {
        self.give_way_to_halt()?;
        let receipt = self
            .submit(command, now)
            .map_err(|e| CommandError::execution("ORDER_SUBMIT_FAILED", &e))?;
        let SubmissionReceipt::Queued {
            internal_id,
            order,
            evaluation,
            admission_write_us,
            anchor_warning,
        } = receipt
        else {
            return self.explain_unsent(receipt);
        };
        self.known_orders.record(&order);
        let batch = self.dispatch_queue();
        // The Paper Engine can fill an order while it is being placed.
        self.absorb_broker_updates();

        let sent = batch.as_ref().and_then(|b| {
            b.events
                .iter()
                .find(|e| e.internal_id() == Some(internal_id))
        });
        match sent {
            Some(event) => self.explain_sent(
                internal_id,
                event,
                &evaluation,
                admission_write_us,
                anchor_warning,
            ),
            None => Ok(json!({
                "status": "queued",
                "internal_id": internal_id,
                "order": order,
                "admission_write_us": admission_write_us,
                "queued_remaining": batch.as_ref().map(|b| b.remaining),
                "interruption": batch
                    .and_then(|b| b.interruption)
                    .map(|i| i.error.to_string()),
            })),
        }
    }

    fn explain_sent(
        &self,
        internal_id: Uuid,
        event: &ExecutionEvent,
        evaluation: &RiskEvaluationResult,
        admission_write_us: u64,
        anchor_warning: Option<String>,
    ) -> CommandResult {
        let failed = |exit_code, code, message: &str, mut detail: Value, order: &Order| {
            detail["internal_id"] = json!(internal_id);
            detail["order"] = json!(order);
            Err(CommandError::new(exit_code, code, message).with_detail(detail))
        };
        match event {
            ExecutionEvent::Acknowledged {
                order,
                broker_order_id,
                latency,
                ledger_error,
                anchor_warnings,
                ..
            } => {
                // The ledger may already hold a fill. If it cannot be read, the order is still
                // at the broker, so report the copy in hand.
                let saved = self.ledger.find_by_internal_id(internal_id).ok().flatten();
                Ok(json!({
                    "status": "acknowledged",
                    "internal_id": internal_id,
                    "broker_order_id": broker_order_id,
                    "order": saved.as_ref().unwrap_or(order),
                    "admission_write_us": admission_write_us,
                    "latency": latency,
                    "ledger_error": ledger_error,
                    "anchor_warning": anchor_warning,
                    "anchor_warnings": anchor_warnings,
                    "risk_outcome": evaluation.outcome,
                }))
            }
            ExecutionEvent::Rejected {
                order,
                plain_reason,
                raw_reason,
                latency,
                ledger_error,
                ..
            } => failed(
                exit_codes::BROKER_REJECTED,
                "BROKER_REJECTED",
                plain_reason,
                json!({
                    "raw_reason": raw_reason,
                    "latency": latency,
                    "ledger_error": ledger_error,
                }),
                order,
            ),
            ExecutionEvent::RateLimitedNotAccepted {
                order,
                detail,
                latency,
                ledger_error,
                ..
            } => failed(
                exit_codes::INFRA_ERROR,
                "BROKER_RATE_LIMITED",
                detail,
                json!({ "latency": latency, "ledger_error": ledger_error }),
                order,
            ),
            ExecutionEvent::AmbiguousUnknown {
                order,
                detail,
                latency,
                ledger_error,
                ..
            } => failed(
                exit_codes::UNKNOWN_ORDER,
                "ORDER_UNKNOWN_AMBIGUOUS",
                detail,
                json!({
                    "latency": latency,
                    "ledger_error": ledger_error,
                    "warning": "The order may be live at the broker. Do not send it again; run `tt reconcile`.",
                }),
                order,
            ),
            ExecutionEvent::DroppedAtDequeue {
                order,
                reason,
                ledger_error,
                ..
            } => failed(
                exit_codes::BLOCKED,
                "DROPPED_AT_DEQUEUE",
                &format!("{reason:?}"),
                json!({ "reason": reason, "ledger_error": ledger_error }),
                order,
            ),
            ExecutionEvent::RateLimitedWaiting { .. } => Ok(json!({
                "status": "queued",
                "internal_id": internal_id,
                "admission_write_us": admission_write_us,
            })),
        }
    }

    /// Reports an order or modify the Risk Gate stopped.
    fn explain_unsent(&mut self, receipt: SubmissionReceipt) -> CommandResult {
        let (order, evaluation, anchor_warning, code, hint) = match receipt {
            SubmissionReceipt::RiskBlocked {
                order,
                evaluation,
                anchor_warning,
                ..
            } => (order, evaluation, anchor_warning, "RISK_BLOCKED", None),
            SubmissionReceipt::WarnRequiresConfirm {
                internal_id,
                order,
                evaluation,
                anchor_warning,
            } => {
                let hint = if order.state == OrderState::Draft {
                    format!("run `tt order confirm-draft {internal_id}` to review it, then add `--confirm --note \"...\"`")
                } else {
                    "repeat the command with `--confirm-warnings --note \"...\"`".to_string()
                };
                let code = "RISK_WARN_CONFIRM_REQUIRED";
                (order, evaluation, anchor_warning, code, Some(hint))
            }
            other => return Err(unexpected(&other)),
        };
        self.known_orders.record(&order);
        if evaluation.trigger_auto_halt {
            let (reason, _) = self.daily_loss()?;
            self.halt(reason);
        }
        let draft_id = (order.state == OrderState::Draft).then_some(order.internal_id);
        Err(
            CommandError::new(exit_codes::BLOCKED, code, evaluation.summary_reason()).with_detail(
                json!({
                    "internal_id": order.internal_id,
                    "draft_internal_id": draft_id,
                    "order": order,
                    "evaluation": evaluation,
                    "anchor_warning": anchor_warning,
                    "hint": hint,
                }),
            ),
        )
    }
}

fn overrides(accept_warnings: bool, note: Option<String>) -> RiskOverrides {
    if accept_warnings {
        RiskOverrides::accept_all(note)
    } else {
        RiskOverrides::accept_none(note)
    }
}

/// Whether `params` describe the order that was placed. Quantity, type and prices are compared only
/// if it was never modified, because the ledger keeps the current terms.
fn unexpected(receipt: &SubmissionReceipt) -> CommandError {
    CommandError::new(
        exit_codes::INFRA_ERROR,
        "UNEXPECTED_RECEIPT",
        format!("unexpected result: {receipt:?}"),
    )
}
