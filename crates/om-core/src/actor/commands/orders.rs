//! Placing, confirming, modifying, cancelling and listing orders.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::clock::Now;
use om_broker::{BrokerError, MarginQuery, SubscriptionPriority};
use om_domain::{
    Exchange, MarketProtection, Money, Order, OrderSource, OrderState, OrderType, Price, Product,
    Side, Validity,
};
use om_ipc::{exit_codes, ModifyOrderParams, PlaceOrderParams};
use om_risk::{
    ExecutionCommand, ExecutionEvent, ExecutionStateProvider, InstrumentMeta, ReplaceOrderCommand,
    ReplaceOutcome, RiskAction, RiskEvaluationRequest, RiskEvaluationResult, RiskGate,
    RiskOverrides, SubmissionReceipt,
};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

const MAX_LISTED_ORDERS: usize = 1_000;

/// How often a modify is prepared, because of news that arrived meanwhile, before it is refused.
const MAX_MODIFY_ATTEMPTS: usize = 3;

/// The complete terms of an order after a modify: what the client asked for, and the order's own
/// terms for the rest.
#[derive(Debug, Serialize)]
struct ProposedTerms {
    order_type: OrderType,
    validity: Validity,
    quantity: u64,
    price: Option<Price>,
    trigger_price: Option<Price>,
    market_protection: Option<MarketProtection>,
}

impl ProposedTerms {
    fn new(params: &ModifyOrderParams, order: &Order) -> Self {
        Self {
            order_type: params.new_order_type.unwrap_or(order.order_type),
            validity: params.new_validity.unwrap_or(order.validity),
            quantity: params.new_quantity.unwrap_or(order.quantity),
            price: params.new_price.or(order.price),
            trigger_price: params.new_trigger_price.or(order.trigger_price),
            market_protection: params.new_market_protection.or(order.market_protection),
        }
    }
}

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

    pub(super) fn own_order(&self, internal_id: Uuid) -> Result<Order, CommandError> {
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
        self.ensure_on_tick(
            params.exchange,
            &params.tradingsymbol,
            params.price,
            params.trigger_price,
        )?;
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
        self.ensure_on_tick(
            draft.exchange,
            &draft.tradingsymbol,
            draft.price,
            draft.trigger_price,
        )?;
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
        self.absorb_broker_updates();
        let order = self.own_order(params.internal_id)?;
        if let Some(reviewed) = params.expected_version {
            ensure_version(&order, reviewed)?;
        }
        let proposed = ProposedTerms::new(&params, &order);
        self.ensure_on_tick(
            order.exchange,
            &order.tradingsymbol,
            proposed.price,
            proposed.trigger_price,
        )?;
        if !params.confirm {
            return Ok(json!({
                "preview": true,
                "action": "modify",
                "confirm_required": true,
                "internal_id": order.internal_id,
                "current": order,
                "proposed": proposed,
            }));
        }
        self.ensure_trading_unlocked()?;
        let overrides = overrides(params.confirm_warnings, params.override_note);
        let receipt = self.prepare_and_send_modify(&order, &proposed, &overrides)?;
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

    /// Sends a modify of `order` that was judged on what the broker says now.
    ///
    /// The broker is read several times while a modify is prepared, and may report something
    /// meanwhile. A fill frees the quantity its order had reserved, and a position can shrink.
    /// After any news, everything is therefore read and worked out again, or the modify is refused
    /// if the news concerned this order.
    fn prepare_and_send_modify(
        &mut self,
        order: &Order,
        proposed: &ProposedTerms,
        overrides: &RiskOverrides,
    ) -> Result<SubmissionReceipt, CommandError> {
        for _ in 0..MAX_MODIFY_ATTEMPTS {
            self.refresh_for_order(order.product, order.side)?;
            let now = self.now();
            let command = self.replace_command(order, proposed, overrides.clone(), now)?;
            if !self.absorb_broker_updates() {
                self.give_way_to_halt()?;
                return self
                    .submit(ExecutionCommand::Replace(Box::new(command)), now)
                    .map_err(|e| CommandError::execution("MODIFY_FAILED", &e));
            }
            let latest = self.own_order(order.internal_id)?;
            ensure_version(&latest, order.version)?;
        }
        Err(order_changed(
            order,
            "orders in this account kept changing while the modify was checked; nothing was sent. Try again",
        ))
    }

    fn replace_command(
        &self,
        order: &Order,
        proposed: &ProposedTerms,
        overrides: RiskOverrides,
        now: Now,
    ) -> Result<ReplaceOrderCommand, CommandError> {
        let (_, contract) = self.contract(order.exchange, &order.tradingsymbol)?;
        let new_remaining = proposed.quantity.saturating_sub(order.filled_quantity);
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
        let new_price = proposed.price.or(proposed.trigger_price).or(last_price);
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
        let estimated_new_margin = margin(new_remaining, new_price);
        self.give_way_to_halt()?;
        // Zero credit if unknown: the modify is then judged as if it were a new order.
        let existing_reserved_margin = margin(old_remaining, old_price).unwrap_or(Money::ZERO);
        Ok(ReplaceOrderCommand {
            internal_id: order.internal_id,
            estimated_new_margin,
            existing_reserved_margin,
            existing_reserved_exposure: Money::new(
                old_price.map_or(Decimal::ZERO, |p| p.as_decimal())
                    * Decimal::from(old_remaining)
                    * contract.contract_multiplier,
            ),
            underlying: contract.underlying,
            is_option: contract.is_option,
            contract_multiplier: contract.contract_multiplier,
            new_order_type: proposed.order_type,
            new_validity: proposed.validity,
            new_quantity: proposed.quantity,
            new_price: proposed.price,
            new_trigger_price: proposed.trigger_price,
            new_market_protection: proposed.market_protection,
            overrides,
            now_utc: now.utc,
        })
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
            return Err(positions_unavailable(&e));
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

    /// Refuses a price the exchange would reject, so that a preview never passes one. An instrument
    /// without a known tick size is left to the broker.
    fn ensure_on_tick(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        limit: Option<Price>,
        trigger: Option<Price>,
    ) -> Result<(), CommandError> {
        let Some(tick) = self
            .hub
            .find_instrument(exchange, tradingsymbol)
            .map(|i| i.tick_size)
            .filter(|tick| *tick > Decimal::ZERO)
        else {
            return Ok(());
        };
        for (name, price) in [("limit", limit), ("trigger", trigger)] {
            let Some(price) = price.filter(|p| !p.is_aligned_to_tick(tick)) else {
                continue;
            };
            let nearest = match price.neighbouring_ticks(tick) {
                (Some(below), Some(above)) => {
                    format!("; the nearest prices are {below} and {above}")
                }
                _ => String::new(),
            };
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "PRICE_NOT_ON_TICK",
                format!(
                    "{name} price {price} is not a multiple of the {tick} tick size for {exchange:?}:{tradingsymbol}{nearest}"
                ),
            ));
        }
        Ok(())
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

fn ensure_version(order: &Order, reviewed: u64) -> Result<(), CommandError> {
    if order.version == reviewed {
        return Ok(());
    }
    Err(order_changed(
        order,
        "the order has changed since it was reviewed; nothing was sent. Preview the change again",
    ))
}

fn order_changed(order: &Order, why: &str) -> CommandError {
    CommandError::new(exit_codes::BLOCKED, "ORDER_CHANGED", why)
        .with_detail(json!({ "order": order }))
}

fn positions_unavailable(error: &BrokerError) -> CommandError {
    CommandError::new(
        exit_codes::INFRA_ERROR,
        "BROKER_POSITIONS_UNAVAILABLE",
        format!("nothing was sent because positions could not be read: {error}"),
    )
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
