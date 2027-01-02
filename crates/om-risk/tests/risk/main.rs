//! Risk Gate, execution pipeline, Halt, Flatten and the Paper Engine.

use chrono::{Duration, TimeZone, Utc};
use om_broker::{
    BrokerAdapter, BrokerError, FeedHealth, HoldingSnapshot, MarketCalendar, ModifyOrderRequest,
    PlaceOrderRequest, QuoteDepthLevel, StalenessTracker, TickFreshness, TickMode,
};
use om_domain::{
    map_broker_status, reconcile_unknown_order, BrokerOrderStatus, ClientTag, Exchange,
    LimitChangeEffect, MarketProtection, Money, Order, OrderEvent, OrderRole, OrderSource,
    OrderState, OrderType, Product, ReconcileMatch, RestrictedTimeWindow, Side, TradingMode,
    TransitionError, TransitionOutcome, Validity,
};
use om_risk::{
    classify_fsm_auto_halt, leg_key, AccountExecutionContext, AccountExecutor, CancelOrderCommand,
    ConsecutiveRejectTracker, DequeueDropReason, ExecutionCommand, ExecutionError, ExecutionEvent,
    FlattenLegPhase, FlattenPricing, FlattenSession, FlattenStatus, FlattenTarget, FlattenTerms,
    HaltController, HaltReason, HoldingPositionSummary, IndianChargeSchedule, PaperBrokerAdapter,
    PaperEngineConfig, PaperExecutionEvent, PaperFault, PositionSnapshotScope, ReplaceOrderCommand,
    ReplaceOutcome, RiskAction, RiskConfigManager, RiskDecisionOutcome, RiskGate,
    RiskMarketSnapshot, RiskOverrides, RuleId, RuleStatus, StopControlError, StopOrderAction,
    StopSnapshot, StopTime, SubmissionReceipt, SymbolPositionSummary, WorkingOrderSummary,
};
use om_storage::{AccountRecord, FileAuditAnchor, Ledger, SecretString};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

#[path = "../common/mod.rs"]
mod common;
use common::*;

mod execution;
mod gate;
mod paper;
mod stop_controls;
