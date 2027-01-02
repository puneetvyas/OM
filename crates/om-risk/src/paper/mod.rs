//! Offline Paper Engine implementing `om_broker::BrokerAdapter` (`STR-1`, `ORD-1..3`, `ADR-22`).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `matching` | Pure price, depth and validation functions |
//! | `charges` | Statutory charge schedule |
//! | `accounting` | Cash, positions, holdings and margin |
//! | `lifecycle` | Fills, expiry and IOC cancellation |
//! | `persistence` | Saving and restoring state |
//! | `state` | In-memory state and its indexes |

mod accounting;
pub mod charges;
mod lifecycle;
pub mod matching;
mod persistence;
mod state;

pub use charges::{IndianChargeBreakdown, IndianChargeSchedule};
pub use persistence::PaperStateSnapshot;

use accounting::{
    available_sellable_cnc_qty, build_margins_snapshot, is_order_reducing_inventory,
    required_margin_for_qty,
};
use chrono::{DateTime, Duration, Utc};
use lifecycle::{cancel_ioc_unfilled, expire_due_orders, try_match_order_against_book};
use matching::{
    session_close_utc, validate_modify_request, validate_place_request,
    validate_sl_trigger_direction, validate_tick_alignment, QuoteBook,
};
use om_broker::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerExecutionUpdate, BrokerTradeSnapshot,
    CancelOrderRequest, FetchBatch, HoldingSnapshot, MarginQuery, MarginsSnapshot, MarketCalendar,
    MarketTick, ModifyOrderRequest, OrderMutationAck, PlaceOrderAck, PlaceOrderRequest,
    PositionEntry, PositionsFetchResult, PositionsSnapshot, SessionInfo, SessionState,
};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Exchange, Money, OrderType, Price, Product, Side,
    TradingMode, Validity,
};
use om_storage::{Ledger, StorageError};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use state::{PaperOrder, PaperPosition, PaperState, RegisteredInstrument, SymbolKey};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;

/// Configurable Paper Engine simulation parameters (`STR-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperEngineConfig {
    pub account_id: String,
    pub starting_cash: Money,
    pub commodity_cash: Option<Money>,
    #[serde(with = "rust_decimal::serde::str")]
    pub slippage_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub auto_market_protection_pct: Decimal,
    pub max_fill_qty_per_tick: Option<u64>,
    pub use_market_depth: bool,
    #[serde(with = "rust_decimal::serde::str")]
    pub mis_margin_fraction: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub nrml_margin_fraction: Decimal,
    pub max_modifications_per_order: u8,
    pub charges: IndianChargeSchedule,
}

impl PaperEngineConfig {
    pub fn with_capital(account_id: impl Into<String>, starting_cash: Money) -> Self {
        Self {
            account_id: account_id.into(),
            starting_cash,
            commodity_cash: None,
            slippage_bps: Decimal::from(2),
            auto_market_protection_pct: Decimal::from(2),
            max_fill_qty_per_tick: None,
            use_market_depth: true,
            mis_margin_fraction: "0.20".parse().unwrap(),
            nrml_margin_fraction: "0.25".parse().unwrap(),
            max_modifications_per_order: 25,
            charges: IndianChargeSchedule::default(),
        }
    }
}

/// Injectable broker fault for `STR-1` and Phase 1F failure drills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaperFault {
    Reject {
        plain_reason: String,
        raw_reason: String,
    },
    AmbiguousLostInTransit(String),
    AmbiguousAcceptedOnExchange(String),
    RateLimited(String),
    /// The adapter refuses for certain before anything reaches the broker.
    NotSent(String),
}

/// Detailed record of a simulated fill including exact Indian statutory charge breakdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperFillEvent {
    pub broker_order_id: String,
    pub broker_trade_id: String,
    pub client_tag: String,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub product: Product,
    pub quantity: u64,
    pub fill_price: Price,
    pub charges: IndianChargeBreakdown,
    pub filled_utc: DateTime<Utc>,
    pub order_status_after: BrokerOrderStatus,
    pub cumulative_filled: u64,
}

/// Postback-like execution event stream emitted by `PaperBrokerAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperExecutionEvent {
    Filled(Box<PaperFillEvent>),
    Cancelled {
        broker_order_id: String,
        client_tag: String,
        filled_quantity: u64,
        reason: String,
        at_utc: DateTime<Utc>,
    },
    Expired {
        broker_order_id: String,
        client_tag: String,
        filled_quantity: u64,
        reason: String,
        at_utc: DateTime<Utc>,
    },
    /// An automatic save failed. New orders are refused until one succeeds.
    PersistenceFailed {
        detail: String,
        at_utc: DateTime<Utc>,
    },
}

/// Offline Paper Engine implementing `om_broker::BrokerAdapter` (`STR-1`, `ORD-1..3`, `ADR-22`).
pub struct PaperBrokerAdapter {
    state: Mutex<PaperState>,
}

impl PaperBrokerAdapter {
    pub fn new(config: PaperEngineConfig, now_utc: DateTime<Utc>) -> Self {
        Self::with_calendar(config, MarketCalendar::default(), now_utc)
    }

    pub fn with_calendar(
        config: PaperEngineConfig,
        calendar: MarketCalendar,
        now_utc: DateTime<Utc>,
    ) -> Self {
        let equity_cash = config.starting_cash;
        let commodity_cash = config.commodity_cash;
        Self {
            state: Mutex::new(PaperState {
                config,
                calendar,
                save_target: None,
                now_utc,
                next_order_seq: 1,
                next_trade_seq: 1,
                instruments: HashMap::new(),
                quote_books: HashMap::new(),
                orders: Vec::new(),
                active_orders_by_symbol: HashMap::new(),
                expiring_orders: BTreeMap::new(),
                trades: Vec::new(),
                fill_events: Vec::new(),
                event_queue: VecDeque::new(),
                positions: HashMap::new(),
                positions_by_symbol: HashMap::new(),
                holdings: Vec::new(),
                total_charges: Money::ZERO,
                equity_cash,
                commodity_cash,
                place_faults: VecDeque::new(),
                modify_faults: VecDeque::new(),
                cancel_faults: VecDeque::new(),
            }),
        }
    }

    /// Saves state to `path` after every change, loading what is already there first.
    ///
    /// Fails if an existing save is unreadable or belongs to another account, mode or schema, or
    /// if `path` cannot be written.
    pub fn with_auto_save_path(self, path: impl AsRef<Path>) -> Result<Self, StorageError> {
        self.state
            .lock()
            .expect("paper state lock")
            .enable_auto_save(path.as_ref())?;
        Ok(self)
    }

    /// Why the latest automatic save failed, or `None` while saves are working.
    pub fn durability_error(&self) -> Option<String> {
        self.state
            .lock()
            .expect("paper state lock")
            .durability_error()
    }

    pub fn snapshot(&self) -> PaperStateSnapshot {
        let st = self.state.lock().expect("paper state lock");
        st.to_snapshot()
    }

    /// Exports the full versioned Paper Engine envelope JSON for encrypted backup bundling (`SEC-3`).
    ///
    /// When an auto-save file is configured and healthy, acquires the mutex only long enough to
    /// copy the file paths and generation ID (O(1), zero order/trade/fill cloning!), then reads
    /// and serializes the persisted base + journal completely off-lock so Halt/Cancel latency is
    /// independent of history size. Falls back to in-memory snapshot for memory-only
    /// adapters.
    pub fn export_saved_json(&self, now_utc: DateTime<Utc>) -> Result<String, StorageError> {
        let is_disk_backed = {
            let st = self.state.lock().expect("paper state lock");
            st.has_save_target()
        };
        if is_disk_backed {
            let mut last_err = None;
            for _ in 0..3 {
                let disk_handle = {
                    let st = self.state.lock().expect("paper state lock");
                    st.disk_save_handle()
                };
                let Some(handle) = disk_handle else {
                    return Err(StorageError::Domain(
                        "paper disk save target is currently unhealthy; retry backup after durability recovers"
                            .into(),
                    ));
                };
                match PaperState::materialize_disk_envelope_off_lock(&handle, now_utc) {
                    Ok(json) => {
                        let same_gen = {
                            let st = self.state.lock().expect("paper state lock");
                            st.disk_save_handle().is_some_and(|h| {
                                h.generation_id == handle.generation_id
                                    && h.expected_journal_seq == handle.expected_journal_seq
                            })
                        };
                        if same_gen {
                            return Ok(json);
                        }
                        last_err = Some(
                            "paper compaction advanced generation during backup export".to_string(),
                        );
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }
            // Never fall back to a full-history clone under the broker mutex for a disk-backed
            // engine; return a retryable backup error so Halt/Cancel stay O(1).
            return Err(StorageError::Domain(format!(
                "paper off-lock backup export did not settle cleanly ({}); retry backup",
                last_err.unwrap_or_else(|| "concurrent compaction".into())
            )));
        }
        let (account_id, charge_version, snap) = {
            let st = self.state.lock().expect("paper state lock");
            (
                st.config.account_id.clone(),
                st.config.charges.version.clone(),
                st.to_snapshot(),
            )
        };
        PaperState::serialize_envelope_json(account_id, charge_version, now_utc, snap)
    }

    pub fn save_to_ledger(
        &self,
        ledger: &mut Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let (account_id, json) = {
            let st = self.state.lock().expect("paper state lock");
            (st.config.account_id.clone(), st.to_saved_json(now_utc)?)
        };
        ledger.save_paper_snapshot_json(&account_id, &json, now_utc)
    }

    pub fn load_from_ledger(
        config: PaperEngineConfig,
        calendar: MarketCalendar,
        ledger: &Ledger,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, StorageError> {
        let adapter = Self::with_calendar(config.clone(), calendar, now_utc);
        if let Some(json) = ledger.load_paper_snapshot_json(&config.account_id)? {
            adapter
                .state
                .lock()
                .expect("paper state lock")
                .restore_saved_json(&json, now_utc)?;
        }
        Ok(adapter)
    }

    pub fn register_instrument(
        &self,
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        instrument_token: u64,
        is_option: bool,
        tick_size: Decimal,
    ) {
        self.register_instrument_with_multiplier(
            exchange,
            tradingsymbol,
            instrument_token,
            is_option,
            tick_size,
            Decimal::ONE,
        );
    }

    pub fn register_instrument_with_multiplier(
        &self,
        exchange: Exchange,
        tradingsymbol: impl Into<String>,
        instrument_token: u64,
        is_option: bool,
        tick_size: Decimal,
        contract_multiplier: Decimal,
    ) {
        let mut st = self.state.lock().expect("paper state lock");
        let key = SymbolKey {
            exchange,
            tradingsymbol: tradingsymbol.into().to_ascii_uppercase(),
        };
        st.instruments.insert(
            key,
            RegisteredInstrument {
                token: instrument_token,
                is_option,
                tick_size: if tick_size > Decimal::ZERO {
                    tick_size
                } else {
                    "0.05".parse().unwrap()
                },
                contract_multiplier: if contract_multiplier > Decimal::ZERO {
                    contract_multiplier
                } else {
                    Decimal::ONE
                },
            },
        );
    }

    pub fn seed_holding(&self, holding: HoldingSnapshot) {
        let mut st = self.state.lock().expect("paper state lock");
        let sym_upper = holding.tradingsymbol.trim().to_ascii_uppercase();
        if let Some(existing) = st.holdings.iter_mut().find(|h| {
            h.exchange == holding.exchange && h.tradingsymbol.eq_ignore_ascii_case(&sym_upper)
        }) {
            existing.quantity = holding.quantity;
            existing.t1_quantity = holding.t1_quantity;
            existing.average_price = holding.average_price;
            existing.last_price = holding.last_price;
        } else {
            let mut h = holding;
            h.tradingsymbol = sym_upper;
            st.holdings.push(h);
        }
        st.auto_save();
    }

    pub fn advance_time(&self, now_utc: DateTime<Utc>) -> Vec<String> {
        let mut st = self.state.lock().expect("paper state lock");
        st.now_utc = now_utc;
        let expired = expire_due_orders(&mut st, now_utc);
        if !expired.is_empty() {
            st.auto_save();
        }
        expired
    }

    pub fn inject_place_fault(&self, fault: PaperFault) {
        let mut st = self.state.lock().expect("paper state lock");
        st.place_faults.push_back(fault);
    }

    pub fn inject_modify_fault(&self, fault: PaperFault) {
        let mut st = self.state.lock().expect("paper state lock");
        st.modify_faults.push_back(fault);
    }

    pub fn inject_cancel_fault(&self, fault: PaperFault) {
        let mut st = self.state.lock().expect("paper state lock");
        st.cancel_faults.push_back(fault);
    }

    pub fn set_max_fill_qty_per_tick(&self, cap: Option<u64>) {
        let mut st = self.state.lock().expect("paper state lock");
        st.config.max_fill_qty_per_tick = cap;
    }

    /// Events since the last drain. Shares one queue with
    /// [`BrokerAdapter::drain_execution_updates`]; use one or the other.
    pub fn drain_events(&self) -> Vec<PaperExecutionEvent> {
        let mut st = self.state.lock().expect("paper state lock");
        st.event_queue.drain(..).collect()
    }

    /// Feeds a market tick into the Paper Engine:
    /// - Replaces the symbol's single authoritative `QuoteBook` (`P1-C`),
    /// - Expires due orders via `expiring_orders` (`NFR-3`),
    /// - Updates MTM ONLY on positions indexed under `positions_by_symbol[sym_key]` (`NFR-3`),
    /// - Matches ONLY active orders indexed under `active_orders_by_symbol[sym_key]`, mutating
    ///   `QuoteBook` IN PLACE so subsequent immediate orders see only remaining depth (`P1-C`)!
    pub fn on_market_tick(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        tick: MarketTick,
    ) -> Vec<PaperFillEvent> {
        let mut st = self.state.lock().expect("paper state lock");
        st.now_utc = tick.received_utc;
        let sym_key = SymbolKey {
            exchange,
            tradingsymbol: tradingsymbol.trim().to_ascii_uppercase(),
        };
        st.quote_books
            .insert(sym_key.clone(), QuoteBook::from_tick(&tick));

        let expired = expire_due_orders(&mut st, tick.received_utc);

        // NFR-3: O(products_on_symbol) MTM update via positions_by_symbol index!
        if let Some(pkeys) = st.positions_by_symbol.get(&sym_key).cloned() {
            for pk in pkeys {
                if let Some(pos) = st.positions.get_mut(&pk) {
                    pos.last_price = tick.last_price;
                }
            }
        }

        let active_indices: Vec<usize> = st
            .active_orders_by_symbol
            .get(&sym_key)
            .cloned()
            .unwrap_or_default();
        if active_indices.is_empty() {
            if !expired.is_empty() {
                st.auto_save();
            }
            return Vec::new();
        }

        let mut new_fills = Vec::new();
        for idx in active_indices {
            if st.orders[idx].is_terminal() {
                continue;
            }
            if let Some(fill) =
                try_match_order_against_book(&mut st, idx, &sym_key, tick.received_utc)
            {
                new_fills.push(fill);
            }
        }
        if !new_fills.is_empty() || !expired.is_empty() {
            st.auto_save();
        }
        new_fills
    }

    pub fn fill_events(&self) -> Vec<PaperFillEvent> {
        let st = self.state.lock().expect("paper state lock");
        st.fill_events.clone()
    }

    pub fn total_charges(&self) -> Money {
        let st = self.state.lock().expect("paper state lock");
        st.total_charges
    }

    pub fn pnl_summary(&self) -> (Money, Money, Money, Money) {
        let st = self.state.lock().expect("paper state lock");
        let realised: Decimal = st
            .positions
            .values()
            .map(|p| p.realised_pnl.as_decimal())
            .sum();
        let unrealised: Decimal = st
            .positions
            .values()
            .map(|p| p.unrealised_pnl().as_decimal())
            .sum();
        let gross = Money::new((realised + unrealised).round_dp(2));
        let net_after_charges =
            Money::new((gross.as_decimal() - st.total_charges.as_decimal()).round_dp(2));
        (
            Money::new(realised.round_dp(2)),
            Money::new(unrealised.round_dp(2)),
            gross,
            net_after_charges,
        )
    }
}

impl PaperState {
    /// The order as it stood at the time of an event, rather than as it stands now.
    fn order_at(
        &self,
        broker_order_id: &str,
        status: BrokerOrderStatus,
        filled_quantity: u64,
        message: Option<String>,
    ) -> Option<BrokerOrderSnapshot> {
        // Recent orders are at the end, and events are almost always about recent orders.
        let order = self
            .orders
            .iter()
            .rev()
            .find(|o| o.broker_order_id == broker_order_id)?;
        Some(BrokerOrderSnapshot {
            status,
            filled_quantity,
            status_message: message,
            ..order.to_snapshot()
        })
    }

    fn execution_update(&self, event: PaperExecutionEvent) -> Option<BrokerExecutionUpdate> {
        match event {
            PaperExecutionEvent::Filled(fill) => Some(BrokerExecutionUpdate {
                order: self.order_at(
                    &fill.broker_order_id,
                    fill.order_status_after.clone(),
                    fill.cumulative_filled,
                    None,
                )?,
                trade: Some(BrokerTradeSnapshot {
                    broker_order_id: fill.broker_order_id.clone(),
                    broker_trade_id: fill.broker_trade_id.clone(),
                    exchange: fill.exchange,
                    tradingsymbol: fill.tradingsymbol.clone(),
                    side: fill.side,
                    product: fill.product,
                    quantity: fill.quantity,
                    average_price: fill.fill_price,
                    fill_timestamp_utc: fill.filled_utc,
                }),
                charges: Some(fill.charges.total),
            }),
            PaperExecutionEvent::Cancelled {
                broker_order_id,
                filled_quantity,
                reason,
                ..
            }
            | PaperExecutionEvent::Expired {
                broker_order_id,
                filled_quantity,
                reason,
                ..
            } => Some(BrokerExecutionUpdate {
                order: self.order_at(
                    &broker_order_id,
                    BrokerOrderStatus::Cancelled,
                    filled_quantity,
                    Some(reason),
                )?,
                trade: None,
                charges: None,
            }),
            // Reported by `degraded_reason`, which also says when it has cleared.
            PaperExecutionEvent::PersistenceFailed { .. } => None,
        }
    }
}

impl BrokerAdapter for PaperBrokerAdapter {
    fn drain_execution_updates(&self) -> Vec<BrokerExecutionUpdate> {
        let mut st = self.state.lock().expect("paper state lock");
        let events: Vec<PaperExecutionEvent> = st.event_queue.drain(..).collect();
        events
            .into_iter()
            .filter_map(|event| st.execution_update(event))
            .collect()
    }

    /// Option writing has no estimate: a fraction of the premium is far below the margin an
    /// exchange would block, and a low figure is worse than none.
    fn estimate_margin(&self, query: &MarginQuery<'_>) -> Option<Money> {
        let st = self.state.lock().expect("paper state lock");
        let instrument = st.instruments.get(&SymbolKey {
            exchange: query.exchange,
            tradingsymbol: query.tradingsymbol.trim().to_ascii_uppercase(),
        })?;
        if instrument.is_option && query.side == Side::Sell {
            return None;
        }
        Some(Money::new(required_margin_for_qty(
            &st.config,
            query.product,
            query.side,
            instrument.is_option,
            query.reference_price.as_decimal(),
            query.quantity,
            instrument.contract_multiplier,
        )))
    }

    fn degraded_reason(&self) -> Option<String> {
        self.durability_error()
    }

    fn kind(&self) -> BrokerAdapterKind {
        BrokerAdapterKind::Paper
    }

    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        let st = self.state.lock().expect("paper state lock");
        SessionInfo {
            account_id: st.config.account_id.clone(),
            mode: TradingMode::Paper,
            adapter: BrokerAdapterKind::Paper,
            state: SessionState::SignedIn,
            user_id: Some(format!("PAPER-{}", st.config.account_id)),
            login_utc: Some(now_utc),
            expires_utc: None,
            message: "Paper Engine active (zero network I/O)".into(),
        }
    }

    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        let st = self.state.lock().expect("paper state lock");
        Ok(build_margins_snapshot(&st, now_utc))
    }

    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        let st = self.state.lock().expect("paper state lock");
        Ok(FetchBatch {
            items: st.orders.iter().map(PaperOrder::to_snapshot).collect(),
            unsupported: Vec::new(),
        })
    }

    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        let st = self.state.lock().expect("paper state lock");
        Ok(FetchBatch {
            items: st.trades.clone(),
            unsupported: Vec::new(),
        })
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        let st = self.state.lock().expect("paper state lock");
        let entries: Vec<PositionEntry> =
            st.positions.values().map(PaperPosition::to_entry).collect();
        Ok(PositionsFetchResult {
            positions: PositionsSnapshot {
                net: entries.clone(),
                day: entries,
                fetched_utc: now_utc,
            },
            unsupported: Vec::new(),
        })
    }

    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
        let st = self.state.lock().expect("paper state lock");
        Ok(FetchBatch {
            items: st.holdings.clone(),
            unsupported: Vec::new(),
        })
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        validate_place_request(req)?;
        let mut st = self.state.lock().expect("paper state lock");

        if !req.confirm {
            return Ok(PlaceOrderAck {
                broker_order_id: "DRYRUN-PAPER".into(),
                dry_run: true,
            });
        }

        st.require_durable()?;

        let lost_reply = take_fault(&mut st.place_faults)?;

        let sym_key = SymbolKey {
            exchange: req.exchange,
            tradingsymbol: req.tradingsymbol.trim().to_ascii_uppercase(),
        };
        let (instrument_token, is_option, tick_size, contract_multiplier) = st
            .instruments
            .get(&sym_key)
            .map(|i| (i.token, i.is_option, i.tick_size, i.contract_multiplier))
            .unwrap_or_else(|| {
                let guessed_opt =
                    sym_key.tradingsymbol.ends_with("CE") || sym_key.tradingsymbol.ends_with("PE");
                let default_tick = if req.exchange == Exchange::CDS {
                    "0.0025".parse().unwrap()
                } else {
                    "0.05".parse().unwrap()
                };
                (0, guessed_opt, default_tick, Decimal::ONE)
            });

        if st.instruments.contains_key(&sym_key) {
            validate_tick_alignment(req.price, req.trigger_price, tick_size)?;
        }

        // Owned CNC holding check
        if req.product == Product::CNC && req.side == Side::Sell {
            let available_cnc = available_sellable_cnc_qty(&st, &sym_key, None);
            if req.quantity > available_cnc {
                return Err(BrokerError::Rejected {
                    plain_reason: format!(
                        "Insufficient CNC delivery holdings/position to sell {} (available: {})",
                        req.quantity, available_cnc
                    ),
                    raw_reason: "Insufficient holding quantity for CNC sell".into(),
                });
            }
        }

        // Cash / margin sufficiency check (including 100% full premium for option buyers!)
        let ref_price_dec = req
            .price
            .or(req.trigger_price)
            .or_else(|| st.quote_books.get(&sym_key).map(|q| q.last_price))
            .map(|p| p.as_decimal())
            .unwrap_or(Decimal::ZERO);
        if !is_order_reducing_inventory(&st, &sym_key, req.product, req.side, req.quantity, None)
            && ref_price_dec > Decimal::ZERO
        {
            let required = required_margin_for_qty(
                &st.config,
                req.product,
                req.side,
                is_option,
                ref_price_dec,
                req.quantity,
                contract_multiplier,
            );
            let margins = build_margins_snapshot(&st, st.now_utc);
            let avail = if req.exchange == Exchange::MCX {
                margins
                    .commodity
                    .map(|c| c.net_available.as_decimal())
                    .unwrap_or(Decimal::ZERO)
            } else {
                margins.equity.net_available.as_decimal()
            };
            if required > avail {
                return Err(BrokerError::Rejected {
                    plain_reason: format!(
                        "Insufficient funds/margin: required ₹{required}, available ₹{avail}"
                    ),
                    raw_reason: format!(
                        "Insufficient funds. Required margin is {required} but available is {avail}"
                    ),
                });
            }
        }

        let now = st.now_utc;
        let expires_utc = match req.validity {
            Validity::TtlMinutes(mins) => Some(now + Duration::minutes(mins as i64)),
            Validity::Day => Some(session_close_utc(req.exchange, now, &st.calendar)),
            Validity::Ioc => None,
        };
        let seq = st.next_order_seq;
        st.next_order_seq += 1;
        let broker_order_id = format!("PORD{seq:08}");

        let initial_status = match req.order_type {
            OrderType::StopLossLimit | OrderType::StopLossMarket => {
                BrokerOrderStatus::TriggerPending
            }
            OrderType::Market | OrderType::Limit => BrokerOrderStatus::Open,
        };

        let order = PaperOrder {
            broker_order_id: broker_order_id.clone(),
            client_tag: req.client_tag.as_str().to_string(),
            exchange: req.exchange,
            tradingsymbol: sym_key.tradingsymbol.clone(),
            instrument_token,
            is_option,
            contract_multiplier,
            tick_size,
            side: req.side,
            product: req.product,
            order_type: req.order_type,
            validity: req.validity,
            quantity: req.quantity,
            filled_quantity: 0,
            price: req.price,
            trigger_price: req.trigger_price,
            market_protection: req.market_protection,
            triggered: matches!(req.order_type, OrderType::Market | OrderType::Limit),
            status: initial_status,
            status_message: None,
            mod_count: 0,
            brokerage_charged_so_far: Decimal::ZERO,
            created_utc: now,
            expires_utc,
        };
        st.orders.push(order);
        let idx = st.orders.len() - 1;
        st.index_active_order(idx);

        // Match IN PLACE against the single authoritative QuoteBook (P1-C)!
        if st.quote_books.contains_key(&sym_key) {
            let _ = try_match_order_against_book(&mut st, idx, &sym_key, now);
        } else if req.validity == Validity::Ioc {
            cancel_ioc_unfilled(&mut st, idx, "IOC unfilled (no quote available)", now);
        }

        st.auto_save();

        if let Some(msg) = lost_reply {
            return Err(BrokerError::AmbiguousNetwork(msg));
        }

        Ok(PlaceOrderAck {
            broker_order_id,
            dry_run: false,
        })
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        validate_modify_request(req)?;
        let mut st = self.state.lock().expect("paper state lock");
        if !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }

        st.require_durable()?;

        let lost_reply = take_fault(&mut st.modify_faults)?;
        let max_mods = st.config.max_modifications_per_order;
        let idx = st
            .orders
            .iter()
            .position(|o| o.broker_order_id == req.broker_order_id)
            .ok_or_else(|| BrokerError::Rejected {
                plain_reason: "Order not found on paper book".into(),
                raw_reason: format!("order_id {} not found", req.broker_order_id),
            })?;

        if st.orders[idx].is_terminal() {
            return Err(BrokerError::Rejected {
                plain_reason: "Cannot modify a completed, cancelled, or rejected order".into(),
                raw_reason: format!(
                    "order {} is in terminal state {:?}",
                    req.broker_order_id, st.orders[idx].status
                ),
            });
        }
        if st.orders[idx].mod_count >= max_mods {
            return Err(BrokerError::Rejected {
                plain_reason: format!("Modification cap ({max_mods}) reached"),
                raw_reason: "Maximum allowed order modifications exceeded".into(),
            });
        }
        if req.quantity <= st.orders[idx].filled_quantity {
            return Err(BrokerError::Rejected {
                plain_reason: "Modified quantity must exceed already-filled quantity".into(),
                raw_reason: format!(
                    "new_qty {} <= filled_qty {}",
                    req.quantity, st.orders[idx].filled_quantity
                ),
            });
        }

        let sym_key = SymbolKey {
            exchange: st.orders[idx].exchange,
            tradingsymbol: st.orders[idx].tradingsymbol.clone(),
        };
        if let Some(inst) = st.instruments.get(&sym_key) {
            validate_tick_alignment(req.price, req.trigger_price, inst.tick_size)?;
        }
        validate_sl_trigger_direction(
            st.orders[idx].side,
            req.order_type,
            req.price,
            req.trigger_price,
        )?;

        let ord_product = st.orders[idx].product;
        let ord_side = st.orders[idx].side;
        let ord_exchange = st.orders[idx].exchange;
        let ord_is_opt = st.orders[idx].is_option;
        let ord_mult = st.orders[idx].contract_multiplier;
        let new_rem = req.quantity.saturating_sub(st.orders[idx].filled_quantity);
        if ord_product == Product::CNC && ord_side == Side::Sell {
            let avail_cnc = available_sellable_cnc_qty(&st, &sym_key, Some(idx));
            if new_rem > avail_cnc {
                return Err(BrokerError::Rejected {
                    plain_reason: format!(
                        "Insufficient CNC delivery holdings to modify sell qty to {} (available: {})",
                        new_rem, avail_cnc
                    ),
                    raw_reason: "Insufficient holding quantity for CNC modify".into(),
                });
            }
        }
        let ref_p = req
            .price
            .or(req.trigger_price)
            .or_else(|| st.quote_books.get(&sym_key).map(|q| q.last_price))
            .map(|p| p.as_decimal())
            .unwrap_or(Decimal::ZERO);
        if !is_order_reducing_inventory(&st, &sym_key, ord_product, ord_side, new_rem, Some(idx))
            && ref_p > Decimal::ZERO
        {
            let new_req_margin = required_margin_for_qty(
                &st.config,
                ord_product,
                ord_side,
                ord_is_opt,
                ref_p,
                new_rem,
                ord_mult,
            );
            let old_ref = st.orders[idx]
                .price
                .or(st.orders[idx].trigger_price)
                .or_else(|| st.quote_books.get(&sym_key).map(|q| q.last_price))
                .map(|p| p.as_decimal())
                .unwrap_or(Decimal::ZERO);
            let old_req_margin = required_margin_for_qty(
                &st.config,
                ord_product,
                ord_side,
                ord_is_opt,
                old_ref,
                st.orders[idx].remaining(),
                ord_mult,
            );
            let delta = (new_req_margin - old_req_margin).max(Decimal::ZERO);
            let margins = build_margins_snapshot(&st, st.now_utc);
            let avail = if ord_exchange == Exchange::MCX {
                margins
                    .commodity
                    .map(|c| c.net_available.as_decimal())
                    .unwrap_or(Decimal::ZERO)
            } else {
                margins.equity.net_available.as_decimal()
            };
            if delta > avail {
                return Err(BrokerError::Rejected {
                    plain_reason: format!(
                        "Insufficient margin for modify: extra ₹{delta} required, available ₹{avail}"
                    ),
                    raw_reason: "Insufficient funds for order modification".into(),
                });
            }
        }

        st.remove_from_active_indexes(idx);
        let now = st.now_utc;
        let new_expires = match req.validity {
            Validity::TtlMinutes(mins) => Some(now + Duration::minutes(mins as i64)),
            Validity::Day => Some(session_close_utc(ord_exchange, now, &st.calendar)),
            Validity::Ioc => None,
        };

        let order = &mut st.orders[idx];
        order.order_type = req.order_type;
        order.validity = req.validity;
        order.quantity = req.quantity;
        order.price = req.price;
        order.trigger_price = req.trigger_price;
        order.market_protection = req.market_protection;
        order.expires_utc = new_expires;
        order.mod_count += 1;

        // Modifying into SL/SL-M resets triggered = false!
        match req.order_type {
            OrderType::Market | OrderType::Limit => {
                order.triggered = true;
                order.status = BrokerOrderStatus::Open;
            }
            OrderType::StopLossLimit | OrderType::StopLossMarket => {
                order.triggered = false;
                order.status = BrokerOrderStatus::TriggerPending;
            }
        }
        st.index_active_order(idx);

        if st.quote_books.contains_key(&sym_key) {
            let _ = try_match_order_against_book(&mut st, idx, &sym_key, now);
        } else if req.validity == Validity::Ioc {
            cancel_ioc_unfilled(&mut st, idx, "IOC unfilled after modify (no quote)", now);
        }

        st.auto_save();

        if let Some(msg) = lost_reply {
            return Err(BrokerError::AmbiguousNetwork(msg));
        }

        Ok(OrderMutationAck {
            broker_order_id: req.broker_order_id.clone(),
            dry_run: false,
        })
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        if req.broker_order_id.trim().is_empty()
            || !req
                .broker_order_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric())
        {
            return Err(BrokerError::InvalidInput(format!(
                "invalid broker_order_id '{}'",
                req.broker_order_id
            )));
        }
        let mut st = self.state.lock().expect("paper state lock");
        if !req.confirm {
            return Ok(OrderMutationAck {
                broker_order_id: req.broker_order_id.clone(),
                dry_run: true,
            });
        }

        let lost_reply = take_fault(&mut st.cancel_faults)?;
        let idx = st
            .orders
            .iter()
            .position(|o| o.broker_order_id == req.broker_order_id)
            .ok_or_else(|| BrokerError::Rejected {
                plain_reason: "Order not found on paper book".into(),
                raw_reason: format!("order_id {} not found", req.broker_order_id),
            })?;

        if st.orders[idx].is_terminal() {
            return Err(BrokerError::Rejected {
                plain_reason: "Cannot cancel an already terminal order".into(),
                raw_reason: format!(
                    "order {} status {:?}",
                    req.broker_order_id, st.orders[idx].status
                ),
            });
        }

        st.remove_from_active_indexes(idx);
        let now = st.now_utc;
        let reason = if st.orders[idx].filled_quantity > 0 {
            format!(
                "Cancelled remainder after partial fill ({}/{})",
                st.orders[idx].filled_quantity, st.orders[idx].quantity
            )
        } else {
            "Cancelled by user".into()
        };
        st.orders[idx].status = BrokerOrderStatus::Cancelled;
        st.orders[idx].status_message = Some(reason.clone());
        let (bid, ctag, fqty) = {
            let ord = &st.orders[idx];
            (
                ord.broker_order_id.clone(),
                ord.client_tag.clone(),
                ord.filled_quantity,
            )
        };
        st.event_queue.push_back(PaperExecutionEvent::Cancelled {
            broker_order_id: bid,
            client_tag: ctag,
            filled_quantity: fqty,
            reason,
            at_utc: now,
        });
        st.auto_save();

        if let Some(msg) = lost_reply {
            return Err(BrokerError::AmbiguousNetwork(msg));
        }

        Ok(OrderMutationAck {
            broker_order_id: req.broker_order_id.clone(),
            dry_run: false,
        })
    }
}

/// Takes the next injected fault. `Err` means the request never took effect; `Ok(Some(msg))` means
/// it must take effect and then report a lost reply.
fn take_fault(faults: &mut VecDeque<PaperFault>) -> Result<Option<String>, BrokerError> {
    match faults.pop_front() {
        None => Ok(None),
        Some(PaperFault::AmbiguousAcceptedOnExchange(msg)) => Ok(Some(msg)),
        Some(PaperFault::AmbiguousLostInTransit(msg)) => Err(BrokerError::AmbiguousNetwork(msg)),
        Some(PaperFault::RateLimited(msg)) => Err(BrokerError::RateLimited(msg)),
        Some(PaperFault::NotSent(msg)) => Err(BrokerError::Connectivity(msg)),
        Some(PaperFault::Reject {
            plain_reason,
            raw_reason,
        }) => Err(BrokerError::Rejected {
            plain_reason,
            raw_reason,
        }),
    }
}
