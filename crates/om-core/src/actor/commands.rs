//! Clean `&mut self` IPC command handlers on [`AccountRuntime`] (replaces 19-arg free functions).

use super::runtime::{estimate_order_margin, AccountRuntime};
use super::snapshot::ActorStateProvider;
use crate::history_sink::OffPathHistorySink;
use crate::ipc::{
    exit_code_for_broker_error, exit_code_for_execution_error, exit_code_for_stop_error,
    exit_codes, IpcCommand, IpcResponse, ModifyOrderParams, PlaceOrderParams,
};
use chrono::{DateTime, Utc};
use om_broker::{run_premarket_checks, PositionEntry, PreMarketInputs};
use om_domain::{MarketProtection, Money, Order, OrderSource, OrderType, Product};
use om_risk::{
    CancelOrderCommand, ExecutionCommand, ExecutionEvent, ExecutionStateProvider, FlattenPricing,
    FlattenSession, FlattenStatus, FlattenTarget, HaltController, HaltReason,
    PositionSnapshotScope, ReplaceOrderCommand, RiskAction, RiskEvaluationRequest, RiskGate,
    RiskOverrides, SubmissionReceipt,
};
use rust_decimal::Decimal;
use std::time::Instant;
use uuid::Uuid;

impl AccountRuntime<'_> {
    pub(crate) fn handle_command(
        &mut self,
        req_id: String,
        command: IpcCommand,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        match command {
            IpcCommand::SessionStatus { .. } => {
                let session = self.adapter.session_info(now_utc);
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "account_id": self.cfg.account_id,
                        "mode": self.cfg.mode,
                        "adapter_kind": self.adapter.kind(),
                        "session": session,
                        "executor_recovered": self.executor.is_recovered(),
                    }),
                )
            }
            IpcCommand::SessionLogout { .. } => IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "account_id": self.cfg.account_id,
                    "mode": self.cfg.mode,
                    "message": "Session logout acknowledged; clear Keychain token via om-core session manager before next live login.",
                }),
            ),
            IpcCommand::SessionPremarket { .. } | IpcCommand::Doctor { .. } => self
                .handle_premarket_or_doctor(
                    req_id,
                    matches!(command, IpcCommand::Doctor { .. }),
                    now_utc,
                    now_mono,
                ),
            IpcCommand::Positions { .. } => match self.adapter.fetch_positions(now_utc) {
                Ok(res) => {
                    self.positions = res.positions.clone();
                    self.positions_fresh = true;
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "account_id": self.cfg.account_id,
                            "mode": self.cfg.mode,
                            "net": res.positions.net,
                            "day": res.positions.day,
                            "unsupported_count": res.unsupported.len(),
                        }),
                    )
                }
                Err(e) => {
                    self.positions_fresh = false;
                    self.positions.net.clear();
                    self.positions.day.clear();
                    IpcResponse::err(
                        req_id,
                        exit_code_for_broker_error(&e),
                        "POSITIONS_FETCH_FAILED",
                        e.to_string(),
                        None,
                    )
                }
            },
            IpcCommand::Holdings { .. } => match self.adapter.fetch_holdings() {
                Ok(batch) => {
                    self.holdings = batch.items.clone();
                    self.holdings_fresh = true;
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "account_id": self.cfg.account_id,
                            "mode": self.cfg.mode,
                            "holdings": batch.items,
                            "unsupported_count": batch.unsupported.len(),
                        }),
                    )
                }
                Err(e) => {
                    self.holdings_fresh = false;
                    self.holdings.clear();
                    IpcResponse::err(
                        req_id,
                        exit_code_for_broker_error(&e),
                        "HOLDINGS_FETCH_FAILED",
                        e.to_string(),
                        None,
                    )
                }
            },
            IpcCommand::Funds { .. } => match self.adapter.fetch_margins(now_utc) {
                Ok(m) => {
                    self.margins = Some(m.clone());
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "account_id": self.cfg.account_id,
                            "mode": self.cfg.mode,
                            "margins": m,
                        }),
                    )
                }
                Err(e) => {
                    self.margins = None;
                    IpcResponse::err(
                        req_id,
                        exit_code_for_broker_error(&e),
                        "FUNDS_FETCH_FAILED",
                        e.to_string(),
                        None,
                    )
                }
            },
            IpcCommand::OrderList {
                open_only, limit, ..
            } => {
                // Ensure latest Paper fills are persisted before reading orders.
                self.drain_paper_events(now_utc, now_mono);
                let res = if open_only {
                    self.ledger
                        .load_open_orders(&self.cfg.account_id, self.cfg.mode)
                } else {
                    self.ledger
                        .list_orders_for_account(&self.cfg.account_id, self.cfg.mode, limit)
                };
                match res {
                    Ok(orders) => IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "account_id": self.cfg.account_id,
                            "mode": self.cfg.mode,
                            "open_only": open_only,
                            "count": orders.len(),
                            "orders": orders,
                        }),
                    ),
                    Err(e) => IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "ORDER_LIST_FAILED",
                        e.to_string(),
                        None,
                    ),
                }
            }
            IpcCommand::OrderShow { internal_id, .. } => {
                self.drain_paper_events(now_utc, now_mono);
                match self.ledger.find_by_internal_id(internal_id) {
                    Ok(Some(order))
                        if order.account_id == self.cfg.account_id
                            && order.mode == self.cfg.mode =>
                    {
                        IpcResponse::ok(req_id, serde_json::json!({ "order": order }))
                    }
                    Ok(_) => IpcResponse::err(
                        req_id,
                        exit_codes::INVALID_INPUT,
                        "ORDER_NOT_FOUND",
                        format!(
                            "order {internal_id} not found for account {}",
                            self.cfg.account_id
                        ),
                        None,
                    ),
                    Err(e) => IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "ORDER_SHOW_FAILED",
                        e.to_string(),
                        None,
                    ),
                }
            }
            IpcCommand::OrderPlace(params) => {
                self.handle_order_place(req_id, *params, now_utc, now_mono)
            }
            IpcCommand::OrderConfirmDraft {
                internal_id,
                confirm,
                override_note,
                ..
            } => self.handle_confirm_draft(
                req_id,
                internal_id,
                confirm,
                override_note,
                now_utc,
                now_mono,
            ),
            IpcCommand::OrderModify(params) => {
                self.handle_order_modify(req_id, *params, now_utc, now_mono)
            }
            IpcCommand::OrderCancel {
                internal_id,
                reason,
                confirm,
                ..
            } => self.handle_order_cancel(req_id, internal_id, reason, confirm, now_utc, now_mono),
            IpcCommand::RiskStatus { .. } => self.handle_risk_status(req_id, now_mono),
            IpcCommand::RiskHalt { note, .. } => {
                // P1: Persist Halt & send cancels IMMEDIATELY without waiting on broker reads!
                let report = self.trigger_immediate_halt(
                    HaltReason::ManualOperator { note },
                    now_utc,
                    now_mono,
                );
                IpcResponse::ok(req_id, serde_json::json!(report))
            }
            IpcCommand::RiskResume { confirm, note, .. } => {
                self.handle_risk_resume(req_id, confirm, note, now_utc)
            }
            IpcCommand::RiskFlatten {
                confirm,
                note,
                symbols,
                bounded_limit_prices,
                ..
            } => self.handle_risk_flatten(
                req_id,
                confirm,
                note,
                symbols,
                bounded_limit_prices,
                now_utc,
                now_mono,
            ),
            IpcCommand::ReconcileNow { .. } => match self.run_reconcile(false, now_utc, now_mono) {
                Ok(report) => IpcResponse::ok(req_id, serde_json::json!(report)),
                Err(e) => {
                    IpcResponse::err(req_id, exit_codes::INFRA_ERROR, "RECONCILE_FAILED", e, None)
                }
            },
            other => IpcResponse::err(
                req_id,
                exit_codes::INVALID_INPUT,
                "UNSUPPORTED_ACTOR_COMMAND",
                format!("command {other:?} is not routed to an account actor"),
                None,
            ),
        }
    }

    fn handle_premarket_or_doctor(
        &mut self,
        req_id: String,
        is_doctor: bool,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let session = self.adapter.session_info(now_utc);
        let margins_res = self.adapter.fetch_margins(now_utc);
        if let Ok(ref m) = margins_res {
            self.margins = Some(m.clone());
        }
        let feed_healthy = self.hub.is_feed_healthy(now_utc, now_mono);
        let feed_status = self.hub.feed_health(now_utc, now_mono);
        let premarket = run_premarket_checks(&PreMarketInputs {
            now_utc,
            mode: self.cfg.mode,
            config: self.config_mgr.active(),
            session: &session,
            observed_egress_ip: self.cfg.observed_egress_ip.as_deref(),
            registered_static_ips: &self.cfg.registered_static_ips,
            clock_measurement: self.cfg.clock_measurement,
            instrument_master_valid_date: self.hub.instrument_valid_date(),
            instrument_diff: None,
            instrument_conflicting_duplicates: &[],
            calendar: Some(&self.cfg.calendar),
            feed_healthy,
            margins: margins_res.as_ref(),
        });
        if !is_doctor {
            return IpcResponse::ok(req_id, serde_json::json!(premarket));
        }
        let audit_verify = self.ledger.verify_audit_chain();
        let audit_json = match &audit_verify {
            Ok(v) => serde_json::json!({
                "ok": true,
                "entries_checked": v.entries_checked,
                "latest_seq": v.latest_seq,
            }),
            Err(e) => serde_json::json!({
                "ok": false,
                "error": e.to_string(),
            }),
        };
        let is_halted = self
            .ledger
            .is_account_halted(&self.cfg.account_id)
            .unwrap_or(true);
        let history_health = self.history_sink.as_deref().map(OffPathHistorySink::health);
        let stale_tokens = self.hub.stale_tokens(now_utc, now_mono);
        IpcResponse::ok(
            req_id,
            serde_json::json!({
                "account_id": self.cfg.account_id,
                "mode": self.cfg.mode,
                "is_halted": is_halted,
                "executor_recovered": self.executor.is_recovered(),
                "instruments_loaded": self.hub.instrument_count(),
                "premarket": premarket,
                "audit_chain": audit_json,
                "feed_health": feed_status,
                "stale_token_count": stale_tokens.len(),
                "queue_stats": self.executor.queue_stats(now_mono),
                "history_sink": history_health,
                "last_reconciliation": self.last_reconciliation,
                "last_reconcile_error": self.last_reconcile_error,
                "paper_durability_error": self.paper_durability_error,
            }),
        )
    }

    fn handle_risk_status(&self, req_id: String, now_mono: Instant) -> IpcResponse {
        let is_halted = self
            .ledger
            .is_account_halted(&self.cfg.account_id)
            .unwrap_or(true);
        let account = self.ledger.get_account(&self.cfg.account_id).ok().flatten();
        let active_flattens: Vec<&FlattenSession> = self
            .flatten_sessions
            .iter()
            .filter(|s| s.status == FlattenStatus::Active)
            .collect();
        IpcResponse::ok(
            req_id,
            serde_json::json!({
                "account_id": self.cfg.account_id,
                "mode": self.cfg.mode,
                "is_halted": is_halted,
                "halt_reason": account.as_ref().and_then(|a| a.halt_reason.clone()),
                "bod_capital": account.as_ref().map(|a| a.bod_capital),
                "active_risk_config": self.config_mgr.active().risk,
                "pending_next_day_risk_update": self.config_mgr.pending_next_day(),
                "queue_stats": self.executor.queue_stats(now_mono),
                "held_unknown_symbols": self.held_unknown_symbols,
                "consecutive_rejects": self.reject_tracker.count(),
                "active_flatten_sessions": active_flattens,
                "last_reconcile_error": self.last_reconcile_error,
                "paper_durability_error": self.paper_durability_error,
            }),
        )
    }

    fn handle_risk_resume(
        &mut self,
        req_id: String,
        confirm: bool,
        note: String,
        now_utc: DateTime<Utc>,
    ) -> IpcResponse {
        if !confirm {
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "action": "resume",
                    "confirm_required": true,
                    "note": note,
                }),
            );
        }
        match HaltController::resume_from_halt(
            &mut self.ledger,
            &self.cfg.account_id,
            true,
            &note,
            now_utc,
        ) {
            Ok(outcome) => IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "account_id": self.cfg.account_id,
                    "resumed": true,
                    "note": note,
                    "write_outcome": format!("{outcome:?}"),
                }),
            ),
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_stop_error(&e),
                "RESUME_FAILED",
                e.to_string(),
                None,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_risk_flatten(
        &mut self,
        req_id: String,
        confirm: bool,
        note: Option<String>,
        symbols: Option<Vec<(om_domain::Exchange, String)>>,
        bounded_limit_prices: Option<std::collections::BTreeMap<String, om_domain::Price>>,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let refresh = self.refresh_broker_snapshots(now_utc);
        if !refresh.positions_ok {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "POSITIONS_UNAVAILABLE",
                format!(
                    "cannot evaluate Flatten without fresh broker positions: {}",
                    refresh.errors.join("; ")
                ),
                None,
            );
        }
        let target = match symbols {
            Some(list) if !list.is_empty() => FlattenTarget::SelectedSymbols(list),
            _ => FlattenTarget::AllPositions,
        };
        if !confirm {
            let matching_positions: Vec<&PositionEntry> = self
                .positions
                .net
                .iter()
                .filter(|p| p.quantity != 0 && target.matches(p.exchange, &p.tradingsymbol))
                .collect();
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "action": "flatten",
                    "confirm_required": true,
                    "target": target,
                    "positions_to_close": matching_positions,
                }),
            );
        }

        let pricing = match bounded_limit_prices {
            Some(prices) if !prices.is_empty() => FlattenPricing::BoundedLimit {
                prices,
                operator_note: note
                    .unwrap_or_else(|| "Operator confirmed bounded-limit flatten".into()),
            },
            _ => FlattenPricing::Market {
                market_protection: MarketProtection::Auto,
            },
        };

        let last_known: Vec<Order> = self.last_known_orders.values().cloned().collect();
        let mut session = match FlattenSession::initiate(
            true,
            target,
            &mut self.executor,
            &mut self.ledger,
            &last_known,
            &self.positions.net,
            &self.holdings,
            now_utc,
            now_mono,
        ) {
            Ok(s) => s,
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_code_for_stop_error(&e),
                    "FLATTEN_INITIATE_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };

        // Drain any immediate Paper cancellations before refreshing barriers (`P0-1`).
        self.drain_paper_events(now_utc, now_mono);
        let _ = session.refresh_barriers(&mut self.ledger, now_utc);

        let cache = match self.snapshot_cache(now_utc) {
            Ok(c) => c,
            Err(e) => {
                self.flatten_pricings.insert(session.flatten_id, pricing);
                self.flatten_sessions.push(session);
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_READ_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };
        let submit_summary = match session.submit_ready_legs(
            &mut self.executor,
            &mut self.ledger,
            &self.positions.net,
            &provider,
            self.config_mgr.active(),
            &pricing,
            now_utc,
            now_mono,
        ) {
            Ok(s) => s,
            Err(e) => {
                self.flatten_pricings.insert(session.flatten_id, pricing);
                self.flatten_sessions.push(session);
                return IpcResponse::err(
                    req_id,
                    exit_code_for_stop_error(&e),
                    "FLATTEN_SUBMIT_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };

        let batch = self.executor.dispatch_ready(
            &mut self.ledger,
            &provider,
            self.config_mgr.active(),
            now_utc,
            now_mono,
        );
        self.process_dispatch_events(&batch.events, now_utc, now_mono);
        let apply_res = session.apply_execution_events(&mut self.ledger, &batch.events, now_utc);

        self.drain_paper_events(now_utc, now_mono);
        let post_refresh = self.refresh_broker_snapshots(now_utc);
        if post_refresh.positions_ok {
            let _ = session.reconcile_positions(
                &mut self.executor,
                &mut self.ledger,
                &self.positions.net,
                PositionSnapshotScope::Complete,
                now_utc,
                now_mono,
            );
        }

        let session_json = serde_json::json!({
            "flatten_id": session.flatten_id,
            "status": session.status,
            "legs": session.legs,
            "queued_legs": submit_summary.queued_legs,
            "blocked_or_warn_legs": submit_summary.blocked_or_warn_legs,
            "still_waiting_legs": submit_summary.still_waiting_legs,
            "persist_error": apply_res.persist_error,
        });
        // Persist pricing alongside active session so `tick()` continues driving waiting/requeued legs (`P0-1`).
        self.flatten_pricings.insert(session.flatten_id, pricing);
        self.flatten_sessions.push(session);
        IpcResponse::ok(req_id, session_json)
    }

    fn handle_order_place(
        &mut self,
        req_id: String,
        params: PlaceOrderParams,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        if params.confirm {
            if let Some(ref rid) = params.request_id {
                if let Ok(Some(existing)) =
                    self.ledger.find_by_request_id(&self.cfg.account_id, rid)
                {
                    return IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "idempotent_replay": true,
                            "internal_id": existing.internal_id,
                            "order": existing,
                        }),
                    );
                }
            }
        }

        // P0-2: Never silently keep stale positions if broker read fails!
        let refresh = self.refresh_broker_snapshots(now_utc);
        if !refresh.positions_ok {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "BROKER_POSITIONS_UNAVAILABLE",
                format!(
                    "refusing order fail-closed because broker positions could not be refreshed: {}",
                    refresh.errors.join("; ")
                ),
                None,
            );
        }
        if params.product == Product::CNC
            && params.side == om_domain::Side::Sell
            && !refresh.holdings_ok
        {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "BROKER_HOLDINGS_UNAVAILABLE",
                format!(
                    "refusing CNC sell fail-closed because broker holdings could not be refreshed: {}",
                    refresh.errors.join("; ")
                ),
                None,
            );
        }

        // P1: Fail closed if ledger open-order / daily-count reads fail!
        let cache = match self.snapshot_cache(now_utc) {
            Ok(c) => c,
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_READ_FAILED",
                    format!(
                        "refusing order fail-closed because ledger state could not be read: {e}"
                    ),
                    None,
                );
            }
        };
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };

        let inst = self
            .hub
            .find_instrument(params.exchange, &params.tradingsymbol);
        let meta = self
            .hub
            .instrument_meta(params.exchange, &params.tradingsymbol);
        let instrument_token = inst.as_ref().map(|i| i.instrument_token).unwrap_or(0);
        let underlying = meta
            .as_ref()
            .map(|m| m.underlying.clone())
            .unwrap_or_else(|| params.tradingsymbol.clone());
        let is_option = meta.as_ref().is_some_and(|m| m.is_option);
        let contract_multiplier = meta
            .as_ref()
            .map(|m| m.contract_multiplier)
            .unwrap_or(Decimal::ONE);

        let market_snap =
            provider.market_snapshot(params.exchange, &params.tradingsymbol, now_utc, now_mono);
        let ref_price = params
            .price
            .or(params.trigger_price)
            .or(market_snap.last_price)
            .map(|p| p.as_decimal())
            .unwrap_or(Decimal::ZERO);
        let notional = Money::new(ref_price * Decimal::from(params.quantity) * contract_multiplier);
        let estimated_order_margin = Some(estimate_order_margin(
            params.product,
            params.side,
            is_option,
            notional,
        ));

        let market_protection = match params.order_type {
            OrderType::Market | OrderType::StopLossMarket => {
                Some(params.market_protection.unwrap_or(MarketProtection::Auto))
            }
            OrderType::Limit | OrderType::StopLossLimit => params.market_protection,
        };

        let overrides = if params.confirm_warnings {
            RiskOverrides {
                confirm_limit_band: true,
                confirm_duplicate: true,
                confirm_stale_manual_limit: true,
                confirm_market_closed: true,
                confirm_mod_warn: true,
                override_note: params.override_note.clone(),
            }
        } else {
            RiskOverrides {
                override_note: params.override_note.clone(),
                ..Default::default()
            }
        };

        let req = RiskEvaluationRequest {
            internal_id: Uuid::now_v7(),
            request_id: params.request_id.clone(),
            account_id: self.cfg.account_id.clone(),
            mode: self.cfg.mode,
            source: OrderSource::Cli,
            role: params.role,
            exchange: params.exchange,
            tradingsymbol: params.tradingsymbol.clone(),
            instrument_token,
            underlying,
            is_option,
            contract_multiplier,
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
            overrides,
            now_utc,
        };

        if !params.confirm {
            let portfolio = provider.portfolio_snapshot(now_utc);
            let eval = RiskGate::evaluate(&req, &portfolio, &market_snap, self.config_mgr.active());
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "confirm_required": true,
                    "mode": self.cfg.mode,
                    "exchange": params.exchange,
                    "tradingsymbol": params.tradingsymbol,
                    "side": params.side,
                    "product": params.product,
                    "order_type": params.order_type,
                    "quantity": params.quantity,
                    "price": params.price,
                    "trigger_price": params.trigger_price,
                    "market_protection": market_protection,
                    "last_price": market_snap.last_price,
                    "tick_freshness": market_snap.tick_freshness,
                    "estimated_order_margin": estimated_order_margin,
                    "risk_outcome": eval.outcome,
                    "is_strictly_risk_reducing": eval.is_strictly_risk_reducing,
                    "summary": eval.summary_reason(),
                    "rules": eval.rules,
                }),
            );
        }

        self.submit_and_dispatch(
            req_id,
            ExecutionCommand::Place(Box::new(req)),
            now_utc,
            now_mono,
        )
    }

    fn handle_confirm_draft(
        &mut self,
        req_id: String,
        internal_id: Uuid,
        confirm: bool,
        override_note: Option<String>,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let draft = match self.ledger.find_by_internal_id(internal_id) {
            Ok(Some(o)) if o.account_id == self.cfg.account_id && o.mode == self.cfg.mode => o,
            Ok(_) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INVALID_INPUT,
                    "ORDER_NOT_FOUND",
                    format!("draft order {internal_id} not found"),
                    None,
                );
            }
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_READ_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };

        // P1 (`CLI-1`, `CLI-2`, `CLI-3`): confirm-draft previews unless `--confirm` is passed!
        if !confirm {
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "action": "confirm_draft",
                    "confirm_required": true,
                    "draft_order": draft,
                    "override_note": override_note,
                }),
            );
        }

        let refresh = self.refresh_broker_snapshots(now_utc);
        if !refresh.positions_ok {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "BROKER_POSITIONS_UNAVAILABLE",
                format!(
                    "refusing draft confirmation fail-closed: {}",
                    refresh.errors.join("; ")
                ),
                None,
            );
        }

        let overrides = RiskOverrides {
            confirm_limit_band: true,
            confirm_duplicate: true,
            confirm_stale_manual_limit: true,
            confirm_market_closed: true,
            confirm_mod_warn: true,
            override_note,
        };
        let cmd = ExecutionCommand::ConfirmWarningDraft {
            internal_id,
            overrides,
            now_utc,
        };
        self.submit_and_dispatch(req_id, cmd, now_utc, now_mono)
    }

    fn submit_and_dispatch(
        &mut self,
        req_id: String,
        cmd: ExecutionCommand,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let cache = match self.snapshot_cache(now_utc) {
            Ok(c) => c,
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_READ_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };
        let active_config = self.config_mgr.active().clone();

        match self
            .executor
            .submit(&mut self.ledger, cmd, &provider, &active_config, now_mono)
        {
            Ok(SubmissionReceipt::RiskBlocked {
                internal_id,
                order,
                evaluation,
                anchor_warning,
            }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                if evaluation.trigger_auto_halt {
                    self.trigger_immediate_halt(
                        HaltReason::DailyLossLimitBreached {
                            daily_loss: Money::ZERO,
                            limit: Money::ZERO,
                        },
                        now_utc,
                        now_mono,
                    );
                }
                IpcResponse::err(
                    req_id,
                    exit_codes::BLOCKED,
                    "RISK_BLOCKED",
                    evaluation.summary_reason(),
                    Some(serde_json::json!({
                        "internal_id": internal_id,
                        "order": order,
                        "evaluation": evaluation,
                        "anchor_warning": anchor_warning,
                    })),
                )
            }
            Ok(SubmissionReceipt::WarnRequiresConfirm {
                internal_id,
                order,
                evaluation,
                anchor_warning,
            }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                IpcResponse::err(
                    req_id,
                    exit_codes::BLOCKED,
                    "RISK_WARN_CONFIRM_REQUIRED",
                    evaluation.summary_reason(),
                    Some(serde_json::json!({
                        "draft_internal_id": internal_id,
                        "order": order,
                        "evaluation": evaluation,
                        "anchor_warning": anchor_warning,
                        "hint": format!("Re-run with `tt order confirm-draft {internal_id} --confirm --note \"...\"` to confirm."),
                    })),
                )
            }
            Ok(SubmissionReceipt::Queued {
                internal_id,
                order,
                evaluation,
                admission_write_us,
                anchor_warning,
            }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                let batch = self.executor.dispatch_ready(
                    &mut self.ledger,
                    &provider,
                    &active_config,
                    now_utc,
                    now_mono,
                );
                self.process_dispatch_events(&batch.events, now_utc, now_mono);
                // Immediately persist any Paper fill generated synchronously during placement (`P1`).
                self.drain_paper_events(now_utc, now_mono);

                let matching_event = batch
                    .events
                    .iter()
                    .find(|ev| ev.internal_id() == Some(internal_id));

                match matching_event {
                    Some(ExecutionEvent::Acknowledged {
                        order,
                        broker_order_id,
                        latency,
                        ledger_error,
                        anchor_warnings,
                        ..
                    }) => {
                        let latest_order = self
                            .ledger
                            .find_by_internal_id(internal_id)
                            .ok()
                            .flatten()
                            .unwrap_or_else(|| (**order).clone());
                        IpcResponse::ok(
                            req_id,
                            serde_json::json!({
                                "status": "acknowledged",
                                "internal_id": internal_id,
                                "broker_order_id": broker_order_id,
                                "order": latest_order,
                                "admission_write_us": admission_write_us,
                                "latency": latency,
                                "ledger_error": ledger_error,
                                "anchor_warning": anchor_warning,
                                "anchor_warnings": anchor_warnings,
                                "risk_outcome": evaluation.outcome,
                            }),
                        )
                    }
                    Some(ExecutionEvent::Rejected {
                        order,
                        plain_reason,
                        raw_reason,
                        latency,
                        ledger_error,
                        ..
                    }) => IpcResponse::err(
                        req_id,
                        exit_codes::BROKER_REJECTED,
                        "BROKER_REJECTED",
                        plain_reason.clone(),
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "raw_reason": raw_reason,
                            "latency": latency,
                            "ledger_error": ledger_error,
                        })),
                    ),
                    Some(ExecutionEvent::RateLimitedNotAccepted {
                        order,
                        detail,
                        latency,
                        ledger_error,
                        ..
                    }) => IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "BROKER_RATE_LIMITED",
                        detail.clone(),
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "latency": latency,
                            "ledger_error": ledger_error,
                        })),
                    ),
                    Some(ExecutionEvent::AmbiguousUnknown {
                        order,
                        detail,
                        latency,
                        ledger_error,
                        ..
                    }) => IpcResponse::err(
                        req_id,
                        exit_codes::UNKNOWN_ORDER,
                        "ORDER_UNKNOWN_AMBIGUOUS",
                        detail.clone(),
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "latency": latency,
                            "ledger_error": ledger_error,
                            "warning": "Order may be live at broker; never auto-resend. Run `tt risk status` or reconcile.",
                        })),
                    ),
                    Some(ExecutionEvent::DroppedAtDequeue {
                        order,
                        reason,
                        ledger_error,
                        ..
                    }) => IpcResponse::err(
                        req_id,
                        exit_codes::BLOCKED,
                        "DROPPED_AT_DEQUEUE",
                        format!("{reason:?}"),
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "reason": reason,
                            "ledger_error": ledger_error,
                        })),
                    ),
                    _ => IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "status": "queued",
                            "internal_id": internal_id,
                            "order": order,
                            "admission_write_us": admission_write_us,
                            "queued_remaining": batch.remaining,
                            "interruption": batch.interruption.map(|i| i.error.to_string()),
                        }),
                    ),
                }
            }
            Ok(other) => IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "UNEXPECTED_RECEIPT",
                format!("unexpected submission receipt: {other:?}"),
                None,
            ),
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_execution_error(&e),
                "ORDER_SUBMIT_FAILED",
                e.to_string(),
                None,
            ),
        }
    }

    fn handle_order_modify(
        &mut self,
        req_id: String,
        params: ModifyOrderParams,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let existing = match self.ledger.find_by_internal_id(params.internal_id) {
            Ok(Some(o)) if o.account_id == self.cfg.account_id && o.mode == self.cfg.mode => o,
            Ok(_) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INVALID_INPUT,
                    "ORDER_NOT_FOUND",
                    format!("order {} not found", params.internal_id),
                    None,
                );
            }
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_ERROR",
                    e.to_string(),
                    None,
                );
            }
        };

        let new_order_type = params.new_order_type.unwrap_or(existing.order_type);
        let new_validity = params.new_validity.unwrap_or(existing.validity);
        let new_quantity = params.new_quantity.unwrap_or(existing.quantity);
        let new_price = params.new_price.or(existing.price);
        let new_trigger_price = params.new_trigger_price.or(existing.trigger_price);
        let new_market_protection = params.new_market_protection.or(existing.market_protection);

        if !params.confirm {
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "action": "modify",
                    "confirm_required": true,
                    "internal_id": existing.internal_id,
                    "current": existing,
                    "proposed": {
                        "order_type": new_order_type,
                        "validity": new_validity,
                        "quantity": new_quantity,
                        "price": new_price,
                        "trigger_price": new_trigger_price,
                        "market_protection": new_market_protection,
                    },
                }),
            );
        }

        let refresh = self.refresh_broker_snapshots(now_utc);
        if !refresh.positions_ok {
            return IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "BROKER_POSITIONS_UNAVAILABLE",
                format!("refusing modify fail-closed: {}", refresh.errors.join("; ")),
                None,
            );
        }
        let cache = match self.snapshot_cache(now_utc) {
            Ok(c) => c,
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_READ_FAILED",
                    e.to_string(),
                    None,
                );
            }
        };
        let provider = ActorStateProvider {
            cache: &cache,
            hub: &self.hub,
        };
        let meta = self
            .hub
            .instrument_meta(existing.exchange, &existing.tradingsymbol);
        let underlying = meta
            .as_ref()
            .map(|m| m.underlying.clone())
            .unwrap_or_else(|| existing.tradingsymbol.clone());
        let is_option = meta.as_ref().is_some_and(|m| m.is_option);
        let contract_multiplier = meta
            .as_ref()
            .map(|m| m.contract_multiplier)
            .unwrap_or(Decimal::ONE);

        let market_snap = provider.market_snapshot(
            existing.exchange,
            &existing.tradingsymbol,
            now_utc,
            now_mono,
        );
        let old_ref = existing
            .price
            .or(existing.trigger_price)
            .or(market_snap.last_price)
            .map(|p| p.as_decimal())
            .unwrap_or(Decimal::ZERO);
        let existing_reserved_exposure = Money::new(
            old_ref * Decimal::from(existing.max_remaining_quantity()) * contract_multiplier,
        );
        let existing_reserved_margin = estimate_order_margin(
            existing.product,
            existing.side,
            is_option,
            existing_reserved_exposure,
        );

        let new_ref = new_price
            .or(new_trigger_price)
            .or(market_snap.last_price)
            .map(|p| p.as_decimal())
            .unwrap_or(Decimal::ZERO);
        let new_remaining = new_quantity.saturating_sub(existing.filled_quantity);
        let new_notional = Money::new(new_ref * Decimal::from(new_remaining) * contract_multiplier);
        let estimated_new_margin = Some(estimate_order_margin(
            existing.product,
            existing.side,
            is_option,
            new_notional,
        ));

        let overrides = if params.confirm_warnings {
            RiskOverrides {
                confirm_limit_band: true,
                confirm_duplicate: true,
                confirm_stale_manual_limit: true,
                confirm_market_closed: true,
                confirm_mod_warn: true,
                override_note: params.override_note,
            }
        } else {
            RiskOverrides {
                override_note: params.override_note,
                ..Default::default()
            }
        };

        let cmd = ExecutionCommand::Replace(Box::new(ReplaceOrderCommand {
            internal_id: existing.internal_id,
            underlying,
            is_option,
            contract_multiplier,
            new_order_type,
            new_validity,
            new_quantity,
            new_price,
            new_trigger_price,
            new_market_protection,
            estimated_new_margin,
            existing_reserved_exposure,
            existing_reserved_margin,
            overrides,
            now_utc,
        }));

        let active_config = self.config_mgr.active().clone();
        match self
            .executor
            .submit(&mut self.ledger, cmd, &provider, &active_config, now_mono)
        {
            Ok(SubmissionReceipt::ReplaceCompleted {
                internal_id,
                order,
                evaluation,
                outcome,
                ledger_error,
            }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                match outcome {
                    om_risk::ReplaceOutcome::Accepted => IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "status": "replace_accepted",
                            "internal_id": internal_id,
                            "order": order,
                            "risk_outcome": evaluation.outcome,
                            "ledger_error": ledger_error,
                        }),
                    ),
                    om_risk::ReplaceOutcome::Rejected { error } => IpcResponse::err(
                        req_id,
                        exit_codes::BROKER_REJECTED,
                        "REPLACE_REJECTED",
                        error,
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "ledger_error": ledger_error,
                        })),
                    ),
                    om_risk::ReplaceOutcome::Ambiguous { error } => IpcResponse::err(
                        req_id,
                        exit_codes::UNKNOWN_ORDER,
                        "REPLACE_AMBIGUOUS",
                        error,
                        Some(serde_json::json!({
                            "internal_id": internal_id,
                            "order": order,
                            "ledger_error": ledger_error,
                        })),
                    ),
                }
            }
            Ok(SubmissionReceipt::RiskBlocked {
                internal_id,
                order,
                evaluation,
                ..
            }) => IpcResponse::err(
                req_id,
                exit_codes::BLOCKED,
                "RISK_BLOCKED",
                evaluation.summary_reason(),
                Some(serde_json::json!({
                    "internal_id": internal_id,
                    "order": order,
                    "evaluation": evaluation,
                })),
            ),
            Ok(SubmissionReceipt::WarnRequiresConfirm {
                internal_id,
                order,
                evaluation,
                ..
            }) => IpcResponse::err(
                req_id,
                exit_codes::BLOCKED,
                "RISK_WARN_CONFIRM_REQUIRED",
                evaluation.summary_reason(),
                Some(serde_json::json!({
                    "internal_id": internal_id,
                    "order": order,
                    "evaluation": evaluation,
                })),
            ),
            Ok(other) => IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "UNEXPECTED_RECEIPT",
                format!("unexpected modify receipt: {other:?}"),
                None,
            ),
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_execution_error(&e),
                "MODIFY_FAILED",
                e.to_string(),
                None,
            ),
        }
    }

    fn handle_order_cancel(
        &mut self,
        req_id: String,
        internal_id: Uuid,
        reason: String,
        confirm: bool,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> IpcResponse {
        let existing = match self.ledger.find_by_internal_id(internal_id) {
            Ok(Some(o)) if o.account_id == self.cfg.account_id && o.mode == self.cfg.mode => o,
            Ok(_) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INVALID_INPUT,
                    "ORDER_NOT_FOUND",
                    format!("order {internal_id} not found"),
                    None,
                );
            }
            Err(e) => {
                return IpcResponse::err(
                    req_id,
                    exit_codes::INFRA_ERROR,
                    "LEDGER_ERROR",
                    e.to_string(),
                    None,
                );
            }
        };
        if !confirm {
            return IpcResponse::ok(
                req_id,
                serde_json::json!({
                    "preview": true,
                    "action": "cancel",
                    "confirm_required": true,
                    "order": existing,
                    "reason": reason,
                }),
            );
        }

        // Cancels always remove risk and must work even if snapshot reads degrade (E12).
        let fallback_cache =
            self.snapshot_cache(now_utc)
                .unwrap_or_else(|_| super::snapshot::ActorSnapshotCache {
                    bod_capital: Money::ZERO,
                    is_halted: true,
                    held_unknown_symbols: self.held_unknown_symbols.clone(),
                    positions: self.positions.clone(),
                    holdings: self.holdings.clone(),
                    margins: self.margins.clone(),
                    working_orders: Vec::new(),
                    orders_today_count: 0,
                    recent_orders: Vec::new(),
                });
        let provider = ActorStateProvider {
            cache: &fallback_cache,
            hub: &self.hub,
        };
        let cmd = ExecutionCommand::Cancel(CancelOrderCommand {
            internal_id,
            reason,
            now_utc,
        });
        let active_config = self.config_mgr.active().clone();
        match self
            .executor
            .submit(&mut self.ledger, cmd, &provider, &active_config, now_mono)
        {
            Ok(SubmissionReceipt::Withdrawn { internal_id, order }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                IpcResponse::ok(
                    req_id,
                    serde_json::json!({
                        "status": "withdrawn",
                        "internal_id": internal_id,
                        "order": order,
                    }),
                )
            }
            Ok(SubmissionReceipt::CancelCompleted {
                internal_id,
                order,
                result,
            }) => {
                self.last_known_orders.insert(internal_id, (*order).clone());
                self.drain_paper_events(now_utc, now_mono);
                if result.broker_accepted || result.broker_error.is_none() {
                    IpcResponse::ok(
                        req_id,
                        serde_json::json!({
                            "status": "cancel_submitted",
                            "internal_id": internal_id,
                            "resent": result.resent,
                            "broker_accepted": result.broker_accepted,
                            "order": order,
                            "ledger_errors": result.ledger_errors,
                            "anchor_warnings": result.anchor_warnings,
                        }),
                    )
                } else {
                    IpcResponse::err(
                        req_id,
                        exit_codes::INFRA_ERROR,
                        "CANCEL_BROKER_FAILED",
                        result
                            .broker_error
                            .unwrap_or_else(|| "cancel failed at broker".into()),
                        Some(serde_json::json!({ "internal_id": internal_id, "order": order })),
                    )
                }
            }
            Ok(other) => IpcResponse::err(
                req_id,
                exit_codes::INFRA_ERROR,
                "UNEXPECTED_RECEIPT",
                format!("unexpected cancel receipt: {other:?}"),
                None,
            ),
            Err(e) => IpcResponse::err(
                req_id,
                exit_code_for_execution_error(&e),
                "CANCEL_FAILED",
                e.to_string(),
                None,
            ),
        }
    }
}
