//! Ordered, single-responsibility risk rule evaluators (`RSK-1..11` + hard invariants).

use super::types::{
    RiskAction, RiskEvaluationRequest, RiskMarketSnapshot, RiskPortfolioSnapshot, RuleId,
    RuleOutcome, RuleStatus,
};
use chrono::{Duration, FixedOffset};
use om_broker::TickFreshness;
use om_domain::{
    Exchange, MarketProtection, Money, OmConfig, OrderRole, OrderSource, OrderType, Price, Product,
    RiskConfig, Side,
};
use rust_decimal::Decimal;

pub(crate) fn ist_offset() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("valid IST +05:30 offset")
}

/// Shared computed context passed across the ordered rule functions.
pub(crate) struct EvalContext<'a> {
    pub req: &'a RiskEvaluationRequest,
    pub portfolio: &'a RiskPortfolioSnapshot,
    pub market: &'a RiskMarketSnapshot,
    pub config: &'a OmConfig,
    pub effective_qty: u64,
    pub is_strictly_risk_reducing: bool,
    pub is_equity: bool,
    pub bod_capital_valid: bool,
    pub ref_price: Option<Price>,
    pub proposed_exposure: Option<Money>,
    pub reserved_exposure: Money,
    pub proposed_margin: Option<Money>,
    pub reserved_margin: Money,
    pub incremental_margin: Money,
}

impl<'a> EvalContext<'a> {
    pub fn build(
        req: &'a RiskEvaluationRequest,
        portfolio: &'a RiskPortfolioSnapshot,
        market: &'a RiskMarketSnapshot,
        config: &'a OmConfig,
    ) -> Self {
        let effective_qty = match req.action {
            RiskAction::NewOrder => req.quantity,
            RiskAction::ModifyOrder {
                existing_quantity,
                existing_filled_quantity,
                ..
            } => existing_quantity
                .max(req.quantity)
                .saturating_sub(existing_filled_quantity),
        };
        let is_strictly_risk_reducing =
            compute_strictly_risk_reducing(req, portfolio, effective_qty);
        let is_equity = matches!(req.exchange, Exchange::NSE | Exchange::BSE);
        let bod_capital_valid = portfolio.bod_capital.as_decimal() > Decimal::ZERO;
        let ref_price = reference_price(req, market);
        let mult = req.contract_multiplier;
        let proposed_notional = if mult > Decimal::ZERO {
            ref_price.map(|p| Money::new(p.as_decimal() * Decimal::from(effective_qty) * mult))
        } else {
            None
        };

        let proposed_exposure = if is_equity {
            proposed_notional
        } else {
            req.estimated_order_margin
                .filter(|m| m.as_decimal() > Decimal::ZERO)
        };
        let reserved_exposure = match (proposed_exposure, &req.action) {
            (
                Some(prop),
                RiskAction::ModifyOrder {
                    existing_reserved_exposure,
                    ..
                },
            ) => prop.max(*existing_reserved_exposure),
            (Some(prop), RiskAction::NewOrder) => prop,
            (
                None,
                RiskAction::ModifyOrder {
                    existing_reserved_exposure,
                    ..
                },
            ) => *existing_reserved_exposure,
            (None, RiskAction::NewOrder) => Money::ZERO,
        };

        let proposed_margin = match req.estimated_order_margin {
            Some(m) if m.as_decimal() >= Decimal::ZERO => Some(m),
            Some(_) => None,
            None if is_equity && req.product == Product::CNC => proposed_notional,
            None => None,
        };
        let reserved_margin = match (proposed_margin, &req.action) {
            (
                Some(prop),
                RiskAction::ModifyOrder {
                    existing_reserved_margin,
                    ..
                },
            ) => prop.max(*existing_reserved_margin),
            (Some(prop), RiskAction::NewOrder) => prop,
            (
                None,
                RiskAction::ModifyOrder {
                    existing_reserved_margin,
                    ..
                },
            ) => *existing_reserved_margin,
            (None, RiskAction::NewOrder) => Money::ZERO,
        };
        let incremental_margin = match req.action {
            RiskAction::NewOrder => reserved_margin,
            RiskAction::ModifyOrder {
                existing_reserved_margin,
                ..
            } => Money::new(
                (reserved_margin.as_decimal() - existing_reserved_margin.as_decimal())
                    .max(Decimal::ZERO),
            ),
        };

        Self {
            req,
            portfolio,
            market,
            config,
            effective_qty,
            is_strictly_risk_reducing,
            is_equity,
            bod_capital_valid,
            ref_price,
            proposed_exposure,
            reserved_exposure,
            proposed_margin,
            reserved_margin,
            incremental_margin,
        }
    }
}

/// Validates `ORD-2` product-to-exchange eligibility.
pub fn is_product_valid_for_exchange(exchange: Exchange, product: Product) -> bool {
    match exchange {
        Exchange::NSE | Exchange::BSE => matches!(product, Product::CNC | Product::MIS),
        Exchange::NFO | Exchange::BFO | Exchange::CDS | Exchange::MCX => {
            matches!(product, Product::NRML | Product::MIS)
        }
    }
}

/// Checks whether `req` strictly reduces an existing position or CNC delivery holding on
/// `(exchange, tradingsymbol, product)` without any possibility of flipping/reversing when combined
/// with other working orders on the same side (`INT-7`, #8, #10c).
pub fn compute_strictly_risk_reducing(
    req: &RiskEvaluationRequest,
    portfolio: &RiskPortfolioSnapshot,
    effective_qty: u64,
) -> bool {
    if effective_qty == 0 {
        return false;
    }
    let pos_net: i64 = portfolio
        .net_positions
        .iter()
        .filter(|p| {
            p.exchange == req.exchange
                && p.tradingsymbol
                    .eq_ignore_ascii_case(req.tradingsymbol.trim())
                && p.product == req.product
        })
        .map(|p| p.net_qty)
        .sum();

    let holding_long: i64 = if req.product == Product::CNC {
        portfolio
            .cnc_holdings
            .iter()
            .filter(|h| {
                h.exchange == req.exchange
                    && h.tradingsymbol
                        .eq_ignore_ascii_case(req.tradingsymbol.trim())
            })
            .fold(0i64, |acc, h| acc.saturating_add(h.quantity as i64))
    } else {
        0
    };

    let effective_net = pos_net.saturating_add(holding_long);

    // P0-E / #5: Never exclude working orders on caller say-so — only exclude `req.internal_id`
    // itself (for in-place ModifyOrder). Conflicting stops MUST be confirmed terminal before a
    // full exit qualifies as strictly risk-reducing (`INT-7`).
    let other_working_same_side: u64 = portfolio
        .working_orders
        .iter()
        .filter(|w| {
            w.internal_id != req.internal_id
                && w.exchange == req.exchange
                && w.tradingsymbol
                    .eq_ignore_ascii_case(req.tradingsymbol.trim())
                && w.product == req.product
                && w.side == req.side
        })
        .fold(0u64, |acc, w| acc.saturating_add(w.max_remaining_qty));

    let combined = effective_qty.saturating_add(other_working_same_side);
    match req.side {
        Side::Sell => effective_net > 0 && combined <= effective_net as u64,
        Side::Buy => effective_net < 0 && combined <= effective_net.unsigned_abs(),
    }
}

pub(crate) fn eval_basic_params(ctx: &EvalContext<'_>, out: &mut Vec<RuleOutcome>) {
    if ctx.req.quantity == 0 || ctx.effective_qty == 0 {
        out.push(RuleOutcome {
            rule_id: RuleId::OrdQty,
            status: RuleStatus::Block,
            detail: "order quantity / effective remaining quantity must be > 0".into(),
        });
    } else if ctx.req.contract_multiplier <= Decimal::ZERO {
        out.push(RuleOutcome {
            rule_id: RuleId::OrdQty,
            status: RuleStatus::Block,
            detail: format!(
                "contract_multiplier must be > 0 (got {})",
                ctx.req.contract_multiplier
            ),
        });
    }
    if ctx.req.tradingsymbol.trim().is_empty() || ctx.req.underlying.trim().is_empty() {
        out.push(RuleOutcome {
            rule_id: RuleId::OrdSym,
            status: RuleStatus::Block,
            detail: "tradingsymbol and underlying must be non-empty".into(),
        });
    }
    if let Some(msg) = validate_order_prices(ctx.req) {
        out.push(RuleOutcome {
            rule_id: RuleId::OrdPrice,
            status: RuleStatus::Block,
            detail: msg.into(),
        });
    }
}

pub(crate) fn eval_product_exchange(ctx: &EvalContext<'_>) -> RuleOutcome {
    if !is_product_valid_for_exchange(ctx.req.exchange, ctx.req.product) {
        RuleOutcome {
            rule_id: RuleId::ProdValid,
            status: RuleStatus::Block,
            detail: format!(
                "product {:?} is not valid on exchange {:?}",
                ctx.req.product, ctx.req.exchange
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::ProdValid,
            status: RuleStatus::Pass,
            detail: format!("{:?} permitted on {:?}", ctx.req.product, ctx.req.exchange),
        }
    }
}

pub(crate) fn eval_market_protection(ctx: &EvalContext<'_>) -> Option<RuleOutcome> {
    if !matches!(
        ctx.req.order_type,
        OrderType::Market | OrderType::StopLossMarket
    ) {
        return None;
    }
    Some(match ctx.req.market_protection {
        Some(MarketProtection::Auto) => RuleOutcome {
            rule_id: RuleId::MktProt,
            status: RuleStatus::Pass,
            detail: "market protection = Auto".into(),
        },
        Some(MarketProtection::Percent(p)) if p > Decimal::ZERO && p <= Decimal::from(100) => {
            RuleOutcome {
                rule_id: RuleId::MktProt,
                status: RuleStatus::Pass,
                detail: format!("market protection = {p}%"),
            }
        }
        _ => RuleOutcome {
            rule_id: RuleId::MktProt,
            status: RuleStatus::Block,
            detail: "Market and SL-M orders require non-zero market_protection (Auto or (0, 100]%)"
                .into(),
        },
    })
}

pub(crate) fn eval_mod_cap(ctx: &EvalContext<'_>) -> Option<RuleOutcome> {
    let RiskAction::ModifyOrder {
        existing_mod_count, ..
    } = ctx.req.action
    else {
        return None;
    };
    let max_mods = ctx.config.broker.zerodha_limits.max_modifications_per_order;
    let warn_at = ctx.config.broker.zerodha_limits.modification_warn_at;
    Some(if existing_mod_count >= max_mods {
        RuleOutcome {
            rule_id: RuleId::ModCap,
            status: RuleStatus::Block,
            detail: format!("modification cap reached ({existing_mod_count}/{max_mods})"),
        }
    } else if existing_mod_count >= warn_at {
        RuleOutcome {
            rule_id: RuleId::ModCap,
            status: resolve_warning_status(
                &ctx.req.source,
                ctx.req.overrides.confirm_mod_warn && ctx.req.overrides.has_note(),
            ),
            detail: format!(
                "approaching modification cap ({existing_mod_count}/{max_mods}, warn at {warn_at})"
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::ModCap,
            status: RuleStatus::Pass,
            detail: format!("mod_count {existing_mod_count}/{max_mods}"),
        }
    })
}

pub(crate) fn eval_halt_state(ctx: &EvalContext<'_>) -> RuleOutcome {
    if ctx.portfolio.is_halted {
        if ctx.is_strictly_risk_reducing {
            RuleOutcome {
                rule_id: RuleId::HaltState,
                status: RuleStatus::PassExemptExit,
                detail: "account halted: strictly risk-reducing exit permitted".into(),
            }
        } else {
            RuleOutcome {
                rule_id: RuleId::HaltState,
                status: RuleStatus::Block,
                detail: "account is HALTED: new risk orders are blocked until operator resumes"
                    .into(),
            }
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::HaltState,
            status: RuleStatus::Pass,
            detail: "account active (not halted)".into(),
        }
    }
}

pub(crate) fn eval_symbol_held(ctx: &EvalContext<'_>) -> RuleOutcome {
    let symbol_held = ctx.portfolio.held_unknown_symbols.iter().any(|(ex, sym)| {
        *ex == ctx.req.exchange && sym.eq_ignore_ascii_case(ctx.req.tradingsymbol.trim())
    });
    if symbol_held {
        RuleOutcome {
            rule_id: RuleId::SymHeld,
            status: RuleStatus::Block,
            detail: format!(
                "{}:{} is held due to an escalated Unknown order; reconcile or resolve first",
                ctx.req.exchange, ctx.req.tradingsymbol
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::SymHeld,
            status: RuleStatus::Pass,
            detail: "symbol not held".into(),
        }
    }
}

pub(crate) fn eval_bod_capital(ctx: &EvalContext<'_>) -> Option<RuleOutcome> {
    if !ctx.bod_capital_valid && !ctx.is_strictly_risk_reducing {
        Some(RuleOutcome {
            rule_id: RuleId::BodCap,
            status: RuleStatus::Block,
            detail: format!(
                "BOD capital must be > 0 (got {}); failing closed",
                ctx.portfolio.bod_capital
            ),
        })
    } else {
        None
    }
}

pub(crate) fn eval_rsk1_order_size(ctx: &EvalContext<'_>) -> RuleOutcome {
    if ctx.is_strictly_risk_reducing {
        return RuleOutcome {
            rule_id: RuleId::Rsk1,
            status: RuleStatus::PassExemptExit,
            detail: format!(
                "risk-reducing exit exempt from order-size cap (exposure={})",
                ctx.reserved_exposure
            ),
        };
    }
    if !ctx.bod_capital_valid {
        return RuleOutcome {
            rule_id: RuleId::Rsk1,
            status: RuleStatus::Block,
            detail: "cannot compute order size % without positive BOD capital".into(),
        };
    }
    let Some(exp) = ctx.proposed_exposure else {
        return RuleOutcome {
            rule_id: RuleId::Rsk1,
            status: RuleStatus::Block,
            detail: if ctx.is_equity {
                "missing positive reference/last price to compute equity notional (fail-closed)"
                    .into()
            } else {
                "missing positive estimated_order_margin for derivative order (fail-closed)".into()
            },
        };
    };
    let worst_exp = ctx.reserved_exposure.max(exp);
    let max_allowed = (ctx.portfolio.bod_capital.as_decimal()
        * ctx.config.risk.max_order_size_pct_capital)
        / Decimal::from(100);
    if worst_exp.as_decimal() > max_allowed {
        RuleOutcome {
            rule_id: RuleId::Rsk1,
            status: RuleStatus::Block,
            detail: format!(
                "order size {worst_exp} exceeds {}% of BOD capital ({max_allowed})",
                ctx.config.risk.max_order_size_pct_capital
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk1,
            status: RuleStatus::Pass,
            detail: format!(
                "order size {worst_exp} <= {max_allowed} ({}% BOD)",
                ctx.config.risk.max_order_size_pct_capital
            ),
        }
    }
}

/// `RSK-2`: Limit price band (3% equity / 20% options).
/// - For `StopLossLimit` orders, compares limit `price` against `trigger_price` so protective stops
///   placed >3% away from current LTP pass while fat-finger limit gaps are still caught (#10a).
/// - When `last_price` is missing, a **manual** `Limit` strictly risk-reducing exit with explicit
///   confirmation + note passes as `PassWithOverride` (#10b); new entries & automated orders fail closed.
pub(crate) fn eval_rsk2_limit_band(ctx: &EvalContext<'_>) -> RuleOutcome {
    if !matches!(
        ctx.req.order_type,
        OrderType::Limit | OrderType::StopLossLimit
    ) {
        return RuleOutcome {
            rule_id: RuleId::Rsk2,
            status: RuleStatus::Pass,
            detail: "non-limit order (RSK-2 limit band not applicable)".into(),
        };
    }

    let band_pct = if ctx.req.is_option {
        ctx.config.risk.max_limit_band_options_pct
    } else {
        ctx.config.risk.max_limit_band_equity_pct
    };

    // For StopLossLimit, validate limit price distance from trigger_price (#10a).
    let (anchor_label, anchor_price) = if ctx.req.order_type == OrderType::StopLossLimit {
        ("trigger_price", ctx.req.trigger_price)
    } else {
        ("LTP", ctx.market.last_price)
    };

    match (ctx.req.price, anchor_price) {
        (Some(limit_p), Some(anchor)) if anchor.as_decimal() > Decimal::ZERO => {
            let diff_pct = ((limit_p.as_decimal() - anchor.as_decimal()).abs()
                * Decimal::from(100))
                / anchor.as_decimal();
            if diff_pct > band_pct {
                let status = resolve_warning_status(
                    &ctx.req.source,
                    ctx.req.overrides.confirm_limit_band && ctx.req.overrides.has_note(),
                );
                RuleOutcome {
                    rule_id: RuleId::Rsk2,
                    status,
                    detail: format!(
                        "limit price {limit_p} deviates {:.2}% from {anchor_label} {anchor} (band {band_pct}%)",
                        diff_pct
                    ),
                }
            } else {
                RuleOutcome {
                    rule_id: RuleId::Rsk2,
                    status: RuleStatus::Pass,
                    detail: format!(
                        "limit price {limit_p} within {band_pct}% of {anchor_label} {anchor} ({:.2}%)",
                        diff_pct
                    ),
                }
            }
        }
        (Some(limit_p), None)
            if ctx.is_strictly_risk_reducing
                && !ctx.req.source.is_automated()
                && ctx.req.overrides.confirm_stale_manual_limit
                && ctx.req.overrides.has_note() =>
        {
            RuleOutcome {
                rule_id: RuleId::Rsk2,
                status: RuleStatus::PassWithOverride,
                detail: format!(
                    "confirmed manual limit exit at {limit_p} permitted despite missing LTP (#10b)"
                ),
            }
        }
        _ => RuleOutcome {
            rule_id: RuleId::Rsk2,
            status: RuleStatus::Block,
            detail: format!(
                "missing positive {anchor_label} or limit price for RSK-2 price-band validation (fail-closed)"
            ),
        },
    }
}

/// `RSK-3`: Risk to stop per trade (`<= 1%` BOD capital), scaled by `contract_multiplier` (#14).
pub(crate) fn eval_rsk3_risk_to_stop(ctx: &EvalContext<'_>) -> RuleOutcome {
    if ctx.is_strictly_risk_reducing {
        return RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::PassExemptExit,
            detail: "risk-reducing exit exempt from RSK-3 entry stop-risk check".into(),
        };
    }
    let Some(stop_p) = ctx.req.planned_stop_price else {
        return RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Pass,
            detail: "no planned_stop_price supplied".into(),
        };
    };
    if !ctx.bod_capital_valid {
        return RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Block,
            detail: "cannot compute risk-to-stop without positive BOD capital".into(),
        };
    }
    let Some(entry_p) = ctx.ref_price else {
        return RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Block,
            detail: "missing reference/last price to evaluate planned_stop_price".into(),
        };
    };
    let stop_valid_side = match ctx.req.side {
        Side::Buy => stop_p.as_decimal() < entry_p.as_decimal(),
        Side::Sell => stop_p.as_decimal() > entry_p.as_decimal(),
    };
    if !stop_valid_side {
        return RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Block,
            detail: format!(
                "invalid planned_stop_price {stop_p} for {:?} entry at {entry_p}",
                ctx.req.side
            ),
        };
    }
    let risk_to_stop = (entry_p.as_decimal() - stop_p.as_decimal()).abs()
        * Decimal::from(ctx.effective_qty)
        * ctx.req.contract_multiplier;
    let max_risk = (ctx.portfolio.bod_capital.as_decimal()
        * ctx.config.risk.max_risk_to_stop_pct_capital)
        / Decimal::from(100);
    if risk_to_stop > max_risk {
        RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Block,
            detail: format!(
                "risk-to-stop {risk_to_stop} (mult={}) exceeds {}% of BOD capital ({max_risk})",
                ctx.req.contract_multiplier, ctx.config.risk.max_risk_to_stop_pct_capital
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk3,
            status: RuleStatus::Pass,
            detail: format!(
                "risk-to-stop {risk_to_stop} (mult={}) <= {max_risk}",
                ctx.req.contract_multiplier
            ),
        }
    }
}

/// `RSK-4`: Daily loss (realised + unrealised >= 3% BOD capital). Returns `(RuleOutcome, trigger_auto_halt)`.
pub(crate) fn eval_rsk4_daily_loss(ctx: &EvalContext<'_>) -> (RuleOutcome, bool) {
    let net_daily_pnl =
        ctx.portfolio.realised_pnl.as_decimal() + ctx.portfolio.unrealised_pnl.as_decimal();
    let daily_loss = if net_daily_pnl < Decimal::ZERO {
        -net_daily_pnl
    } else {
        Decimal::ZERO
    };
    if !ctx.bod_capital_valid {
        return (
            RuleOutcome {
                rule_id: RuleId::Rsk4,
                status: if ctx.is_strictly_risk_reducing {
                    RuleStatus::PassExemptExit
                } else {
                    RuleStatus::Block
                },
                detail: "cannot compute daily loss % without positive BOD capital".into(),
            },
            false,
        );
    }
    let max_daily_loss = (ctx.portfolio.bod_capital.as_decimal()
        * ctx.config.risk.max_daily_loss_pct_capital)
        / Decimal::from(100);
    if daily_loss >= max_daily_loss {
        if ctx.is_strictly_risk_reducing {
            (
                RuleOutcome {
                    rule_id: RuleId::Rsk4,
                    status: RuleStatus::PassExemptExit,
                    detail: format!(
                        "daily loss {daily_loss} >= {max_daily_loss} ({}% BOD): auto-Halt triggered, risk-reducing exit allowed",
                        ctx.config.risk.max_daily_loss_pct_capital
                    ),
                },
                true,
            )
        } else {
            (
                RuleOutcome {
                    rule_id: RuleId::Rsk4,
                    status: RuleStatus::Block,
                    detail: format!(
                        "daily loss {daily_loss} >= {max_daily_loss} ({}% BOD): new risk blocked and auto-Halt triggered",
                        ctx.config.risk.max_daily_loss_pct_capital
                    ),
                },
                true,
            )
        }
    } else {
        (
            RuleOutcome {
                rule_id: RuleId::Rsk4,
                status: RuleStatus::Pass,
                detail: format!("daily loss {daily_loss} < {max_daily_loss}"),
            },
            false,
        )
    }
}

/// `MARGIN-FRESH` (`P1-2`) + `RSK-5`: validates margin snapshot freshness AND post-order utilisation <= 80%.
pub(crate) fn eval_rsk5_margin_utilisation(ctx: &EvalContext<'_>, out: &mut Vec<RuleOutcome>) {
    if ctx.is_strictly_risk_reducing {
        out.push(RuleOutcome {
            rule_id: RuleId::MarginFresh,
            status: RuleStatus::PassExemptExit,
            detail: "risk-reducing exit exempt from margin freshness block".into(),
        });
        out.push(RuleOutcome {
            rule_id: RuleId::Rsk5,
            status: RuleStatus::PassExemptExit,
            detail: "risk-reducing exit exempt from margin utilisation cap".into(),
        });
        return;
    }

    let Some(margins) = ctx.portfolio.margins.as_ref() else {
        out.push(RuleOutcome {
            rule_id: RuleId::MarginFresh,
            status: RuleStatus::Block,
            detail: "missing margin snapshot (fail-closed)".into(),
        });
        out.push(RuleOutcome {
            rule_id: RuleId::Rsk5,
            status: RuleStatus::Block,
            detail: format!(
                "missing margin snapshot for {:?} segment (fail-closed)",
                ctx.req.exchange
            ),
        });
        return;
    };

    // P1-2: Reject stale or future-dated margin snapshots fail-closed!
    let age = ctx.req.now_utc.signed_duration_since(margins.fetched_utc);
    let max_age = Duration::seconds(ctx.config.risk.max_margin_snapshot_age_secs as i64);
    if age > max_age || age < Duration::seconds(-5) {
        out.push(RuleOutcome {
            rule_id: RuleId::MarginFresh,
            status: RuleStatus::Block,
            detail: format!(
                "margin snapshot age {}s outside allowed [-5s, {}s] (fail-closed, P1-2)",
                age.num_seconds(),
                ctx.config.risk.max_margin_snapshot_age_secs
            ),
        });
    } else {
        out.push(RuleOutcome {
            rule_id: RuleId::MarginFresh,
            status: RuleStatus::Pass,
            detail: format!(
                "margin snapshot age {}s <= {}s",
                age.num_seconds(),
                ctx.config.risk.max_margin_snapshot_age_secs
            ),
        });
    }

    let seg = match ctx.req.exchange {
        Exchange::MCX => margins.commodity.as_ref(),
        _ => Some(&margins.equity),
    };
    let rsk5 = match (seg, ctx.proposed_margin) {
        (None, _) => RuleOutcome {
            rule_id: RuleId::Rsk5,
            status: RuleStatus::Block,
            detail: format!(
                "missing margin segment for {:?} (fail-closed)",
                ctx.req.exchange
            ),
        },
        (Some(segment), _) if !segment.enabled => RuleOutcome {
            rule_id: RuleId::Rsk5,
            status: RuleStatus::Block,
            detail: format!("margin segment for {:?} is disabled", ctx.req.exchange),
        },
        (Some(_), None) => RuleOutcome {
            rule_id: RuleId::Rsk5,
            status: RuleStatus::Block,
            detail: "missing valid estimated_order_margin for RSK-5 (fail-closed)".into(),
        },
        (Some(segment), Some(_)) => {
            let inc = ctx.incremental_margin.as_decimal();
            let total_base = segment.used_margin.as_decimal() + segment.net_available.as_decimal();
            if total_base <= Decimal::ZERO {
                RuleOutcome {
                    rule_id: RuleId::Rsk5,
                    status: RuleStatus::Block,
                    detail: "segment margin total base <= 0 (fail-closed)".into(),
                }
            } else if inc > segment.net_available.as_decimal() {
                RuleOutcome {
                    rule_id: RuleId::Rsk5,
                    status: RuleStatus::Block,
                    detail: format!(
                        "incremental margin {inc} exceeds net available {}",
                        segment.net_available
                    ),
                }
            } else {
                let post_used = segment.used_margin.as_decimal() + inc;
                let post_util_pct = (post_used * Decimal::from(100)) / total_base;
                if post_util_pct > ctx.config.risk.max_margin_utilisation_pct {
                    RuleOutcome {
                        rule_id: RuleId::Rsk5,
                        status: RuleStatus::Block,
                        detail: format!(
                            "post-order margin utilisation {:.2}% exceeds {}%",
                            post_util_pct, ctx.config.risk.max_margin_utilisation_pct
                        ),
                    }
                } else {
                    RuleOutcome {
                        rule_id: RuleId::Rsk5,
                        status: RuleStatus::Pass,
                        detail: format!(
                            "post-order margin utilisation {:.2}% <= {}%",
                            post_util_pct, ctx.config.risk.max_margin_utilisation_pct
                        ),
                    }
                }
            }
        }
    };
    out.push(rsk5);
}

pub(crate) fn eval_rsk6_underlying_exposure(ctx: &EvalContext<'_>) -> RuleOutcome {
    if ctx.is_strictly_risk_reducing {
        return RuleOutcome {
            rule_id: RuleId::Rsk6,
            status: RuleStatus::PassExemptExit,
            detail: "risk-reducing exit exempt from single-underlying exposure cap".into(),
        };
    }
    if !ctx.bod_capital_valid {
        return RuleOutcome {
            rule_id: RuleId::Rsk6,
            status: RuleStatus::Block,
            detail: "cannot compute underlying exposure % without positive BOD capital".into(),
        };
    }
    if ctx.proposed_exposure.is_none() {
        return RuleOutcome {
            rule_id: RuleId::Rsk6,
            status: RuleStatus::Block,
            detail: "missing order exposure to evaluate RSK-6 (fail-closed)".into(),
        };
    }
    let pos_exp: Decimal = ctx
        .portfolio
        .net_positions
        .iter()
        .filter(|p| p.underlying.eq_ignore_ascii_case(ctx.req.underlying.trim()))
        .map(|p| p.exposure.as_decimal().abs())
        .sum();
    let working_exp: Decimal = ctx
        .portfolio
        .working_orders
        .iter()
        .filter(|w| {
            w.internal_id != ctx.req.internal_id
                && w.underlying.eq_ignore_ascii_case(ctx.req.underlying.trim())
        })
        .map(|w| w.reserved_exposure.as_decimal().abs())
        .sum();
    let total_underlying_exp = pos_exp + working_exp + ctx.reserved_exposure.as_decimal().abs();
    let max_underlying = (ctx.portfolio.bod_capital.as_decimal()
        * ctx.config.risk.max_single_underlying_pct_capital)
        / Decimal::from(100);
    if total_underlying_exp > max_underlying {
        RuleOutcome {
            rule_id: RuleId::Rsk6,
            status: RuleStatus::Block,
            detail: format!(
                "underlying '{}' exposure {total_underlying_exp} (pos={pos_exp} + working={working_exp} + order={}) exceeds {}% BOD ({max_underlying})",
                ctx.req.underlying, ctx.reserved_exposure, ctx.config.risk.max_single_underlying_pct_capital
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk6,
            status: RuleStatus::Pass,
            detail: format!(
                "underlying '{}' exposure {total_underlying_exp} <= {max_underlying}",
                ctx.req.underlying
            ),
        }
    }
}

pub(crate) fn eval_rsk7_duplicate(ctx: &EvalContext<'_>) -> RuleOutcome {
    let dup_window = Duration::seconds(ctx.config.risk.duplicate_order_window_secs as i64);
    let duplicate_match = ctx.portfolio.recent_orders.iter().find(|r| {
        if r.internal_id == ctx.req.internal_id {
            return false;
        }
        if let (Some(a), Some(b)) = (&r.request_id, &ctx.req.request_id) {
            if a == b {
                return false;
            }
        }
        let same_shape = r.exchange == ctx.req.exchange
            && r.tradingsymbol
                .eq_ignore_ascii_case(ctx.req.tradingsymbol.trim())
            && r.side == ctx.req.side
            && r.quantity == ctx.req.quantity;
        if !same_shape {
            return false;
        }
        let delta = ctx.req.now_utc.signed_duration_since(r.submitted_utc);
        delta.num_milliseconds().abs() <= dup_window.num_milliseconds()
    });
    if let Some(dup) = duplicate_match {
        RuleOutcome {
            rule_id: RuleId::Rsk7,
            status: resolve_warning_status(
                &ctx.req.source,
                ctx.req.overrides.confirm_duplicate && ctx.req.overrides.has_note(),
            ),
            detail: format!(
                "duplicate order detected within {}s of order {} ({}:{} {:?} qty={})",
                ctx.config.risk.duplicate_order_window_secs,
                dup.internal_id,
                ctx.req.exchange,
                ctx.req.tradingsymbol,
                ctx.req.side,
                ctx.req.quantity
            ),
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk7,
            status: RuleStatus::Pass,
            detail: "no duplicate order within window".into(),
        }
    }
}

pub(crate) fn eval_rsk8_rate_limit_trace(ctx: &EvalContext<'_>) -> RuleOutcome {
    RuleOutcome {
        rule_id: RuleId::Rsk8,
        status: RuleStatus::Pass,
        detail: format!(
            "enforced by RateLimitQueue ({}/s, {}/min, TTL {}s, reserved exit lane)",
            ctx.config.risk.internal_max_orders_per_sec,
            ctx.config.broker.zerodha_limits.max_orders_per_min,
            ctx.config.risk.queue_ttl_secs
        ),
    }
}

pub(crate) fn eval_rsk9_daily_count(ctx: &EvalContext<'_>) -> RuleOutcome {
    if ctx.portfolio.orders_today_count >= ctx.config.risk.internal_max_orders_per_day {
        if ctx.is_strictly_risk_reducing {
            RuleOutcome {
                rule_id: RuleId::Rsk9,
                status: RuleStatus::PassExemptExit,
                detail: format!(
                    "daily order count {}/{} reached: risk-reducing exit allowed",
                    ctx.portfolio.orders_today_count, ctx.config.risk.internal_max_orders_per_day
                ),
            }
        } else {
            RuleOutcome {
                rule_id: RuleId::Rsk9,
                status: RuleStatus::Block,
                detail: format!(
                    "daily order count {} reached limit {}",
                    ctx.portfolio.orders_today_count, ctx.config.risk.internal_max_orders_per_day
                ),
            }
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk9,
            status: RuleStatus::Pass,
            detail: format!(
                "daily order count {}/{}",
                ctx.portfolio.orders_today_count, ctx.config.risk.internal_max_orders_per_day
            ),
        }
    }
}

pub(crate) fn eval_rsk10_staleness(ctx: &EvalContext<'_>) -> RuleOutcome {
    match ctx.market.tick_freshness {
        TickFreshness::Fresh => RuleOutcome {
            rule_id: RuleId::Rsk10,
            status: RuleStatus::Pass,
            detail: "live tick is fresh (dual-clock verified)".into(),
        },
        TickFreshness::Stale
        | TickFreshness::NoTickReceived
        | TickFreshness::UncertainMarketHours => {
            let is_market_order = matches!(
                ctx.req.order_type,
                OrderType::Market | OrderType::StopLossMarket
            );
            if ctx.req.source.is_automated() || is_market_order {
                RuleOutcome {
                    rule_id: RuleId::Rsk10,
                    status: RuleStatus::Block,
                    detail: format!(
                        "price freshness {:?} blocks automated and market/SL-M orders",
                        ctx.market.tick_freshness
                    ),
                }
            } else {
                RuleOutcome {
                    rule_id: RuleId::Rsk10,
                    status: resolve_warning_status(
                        &ctx.req.source,
                        ctx.req.overrides.confirm_stale_manual_limit
                            && ctx.req.overrides.has_note(),
                    ),
                    detail: format!(
                        "price freshness {:?} on manual limit order requires confirmation",
                        ctx.market.tick_freshness
                    ),
                }
            }
        }
        TickFreshness::MarketClosed => RuleOutcome {
            rule_id: RuleId::Rsk10,
            status: resolve_warning_status(
                &ctx.req.source,
                ctx.req.overrides.confirm_market_closed && ctx.req.overrides.has_note(),
            ),
            detail: "exchange market is currently closed".into(),
        },
    }
}

pub(crate) fn eval_rsk11_restrictions(ctx: &EvalContext<'_>) -> RuleOutcome {
    if let Some(reason) = check_rsk11_restrictions(ctx.req, &ctx.config.risk) {
        if ctx.is_strictly_risk_reducing && ctx.req.role == OrderRole::Flatten {
            RuleOutcome {
                rule_id: RuleId::Rsk11,
                status: RuleStatus::PassExemptExit,
                detail: format!("emergency Flatten exit exempt from restriction ({reason})"),
            }
        } else {
            RuleOutcome {
                rule_id: RuleId::Rsk11,
                status: RuleStatus::Block,
                detail: reason,
            }
        }
    } else {
        RuleOutcome {
            rule_id: RuleId::Rsk11,
            status: RuleStatus::Pass,
            detail: "symbol, product, and IST trading hour permitted".into(),
        }
    }
}

fn resolve_warning_status(source: &OrderSource, manual_override_confirmed: bool) -> RuleStatus {
    if source.is_automated() {
        RuleStatus::Block
    } else if manual_override_confirmed {
        RuleStatus::PassWithOverride
    } else {
        RuleStatus::WarnRequiresConfirm
    }
}

fn validate_order_prices(req: &RiskEvaluationRequest) -> Option<&'static str> {
    let positive = |p: Price| p.as_decimal() > Decimal::ZERO;
    match req.order_type {
        OrderType::Market => None,
        OrderType::Limit => match req.price {
            Some(p) if positive(p) => None,
            _ => Some("Limit order requires a positive limit price"),
        },
        OrderType::StopLossLimit => match (req.price, req.trigger_price) {
            (Some(p), Some(t)) if positive(p) && positive(t) => None,
            _ => Some("StopLossLimit order requires positive price and trigger_price"),
        },
        OrderType::StopLossMarket => match req.trigger_price {
            Some(t) if positive(t) => None,
            _ => Some("StopLossMarket order requires a positive trigger_price"),
        },
    }
}

fn reference_price(req: &RiskEvaluationRequest, market: &RiskMarketSnapshot) -> Option<Price> {
    match req.order_type {
        OrderType::Limit | OrderType::StopLossLimit => req.price.or(market.last_price),
        OrderType::Market => market.last_price,
        OrderType::StopLossMarket => market.last_price.or(req.trigger_price),
    }
    .filter(|p| p.as_decimal() > Decimal::ZERO)
}

fn check_rsk11_restrictions(req: &RiskEvaluationRequest, risk: &RiskConfig) -> Option<String> {
    let qualified = format!("{}:{}", req.exchange, req.tradingsymbol.trim());
    let bare = req.tradingsymbol.trim();
    for restricted in &risk.restricted_symbols {
        let r = restricted.trim();
        if r.eq_ignore_ascii_case(&qualified) || r.eq_ignore_ascii_case(bare) {
            return Some(format!("symbol '{qualified}' is in restricted_symbols"));
        }
    }

    let prod_str = match req.product {
        Product::CNC => "CNC",
        Product::MIS => "MIS",
        Product::NRML => "NRML",
    };
    for restricted in &risk.restricted_products {
        if restricted.trim().eq_ignore_ascii_case(prod_str) {
            return Some(format!("product '{prod_str}' is in restricted_products"));
        }
    }

    let ist_time = req.now_utc.with_timezone(&ist_offset()).time();
    for window in &risk.restricted_hours {
        match window.contains_ist(req.exchange, ist_time) {
            Ok(true) => {
                return Some(format!(
                    "IST time {} falls inside restricted_hours [{}, {})",
                    ist_time.format("%H:%M:%S"),
                    window.start_ist,
                    window.end_ist
                ));
            }
            Ok(false) => {}
            Err(err) => {
                return Some(format!(
                    "invalid restricted_hours window (fail-closed): {err}"
                ));
            }
        }
    }
    None
}
