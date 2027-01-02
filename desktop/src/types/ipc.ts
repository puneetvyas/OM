export const IPC_SCHEMA_VERSION = 1 as const;

export const EXIT_CODES = {
  OK: 0,
  INVALID_INPUT: 2,
  BLOCKED: 3,
  BROKER_REJECTED: 4,
  SESSION_EXPIRED: 5,
  INFRA_ERROR: 6,
  UNKNOWN_ORDER: 7,
} as const;

export type Exchange = "NSE" | "BSE" | "NFO" | "BFO" | "CDS" | "MCX";
export type TradingMode = "Paper" | "Live";
export type Side = "Buy" | "Sell";
export type Product = "CNC" | "MIS" | "NRML";
export type OrderType = "Market" | "Limit" | "StopLossLimit" | "StopLossMarket";
export type Validity = "Day" | "Ioc" | { TtlMinutes: number };
export type OrderRole = "Entry" | "Exit" | "Flatten" | "Basket";
export type CandleInterval = "Minute1" | "Minute5" | "Minute15" | "Hour1" | "Day1";
export type FeedHealth = "Healthy" | "DegradedWarning" | "Unhealthy";

/** Mirrors `om_domain::OrderState`. */
export type OrderStateWire =
  | "Draft"
  | "RiskCheck"
  | "Submitting"
  | { Unknown: { escalated: boolean } }
  | "Acknowledged"
  | "PartiallyFilled"
  | "Filled"
  | "PartiallyCancelled"
  | "Blocked"
  | "NotFilled";

export function normalizeOrderState(state: unknown): {
  label: string;
  isUnknown: boolean;
  isEscalated: boolean;
  isCancellable: boolean;
} {
  if (typeof state === "string") {
    return {
      label: state,
      isUnknown: false,
      isEscalated: false,
      isCancellable:
        state === "Acknowledged" ||
        state === "PartiallyFilled" ||
        state === "RiskCheck" ||
        state === "Submitting",
    };
  }
  if (state && typeof state === "object" && "Unknown" in state) {
    const escalated = Boolean((state as { Unknown?: { escalated?: boolean } }).Unknown?.escalated);
    return {
      label: escalated ? "Unknown (Escalated)" : "Unknown",
      isUnknown: true,
      isEscalated: escalated,
      isCancellable: true,
    };
  }
  return { label: "UnknownState", isUnknown: false, isEscalated: false, isCancellable: false };
}

export interface OrderWireRow {
  internal_id: string;
  exchange: Exchange;
  tradingsymbol: string;
  side: Side;
  product: Product;
  order_type: OrderType;
  validity: Validity;
  quantity: number;
  filled_quantity: number;
  price?: string | null;
  trigger_price?: string | null;
  state: OrderStateWire;
  /** Goes up with every saved change to the order. */
  version?: number;
  /** The broker's latest status word, such as `"Cancelled"`. */
  broker_sub_status?: string | null;
  /** Why the order ended without filling, in plain words. */
  reject_reason_plain?: string | null;
  in_flight?: { pending_cancel: boolean; pending_replace: unknown };
  updated_utc?: string;
}

/** The service's answer to an unconfirmed modify: the order as it is, and as it would be. */
export interface ModifyPreview {
  current: OrderWireRow;
  proposed: Pick<OrderWireRow, "quantity" | "price" | "trigger_price">;
}

/** What to show for an order's state. `NotFilled` covers several endings, told apart by the broker status. */
export function describeOrderState(order: OrderWireRow): string {
  const brokerStatus = order.broker_sub_status?.toUpperCase();
  switch (order.state) {
    case "NotFilled":
      if (brokerStatus === "CANCELLED") return "Cancelled";
      if (brokerStatus === "REJECTED") return "Rejected";
      return "Not filled";
    case "PartiallyCancelled":
      return "Part filled, rest cancelled";
    case "PartiallyFilled":
      return "Part filled";
    case "Acknowledged":
      return "Open";
    default:
      return normalizeOrderState(order.state).label;
  }
}

/** Whether a modify can be sent: the order rests at the broker and no other change is pending. */
export function isModifiable(order: OrderWireRow): boolean {
  const resting = order.state === "Acknowledged" || order.state === "PartiallyFilled";
  return resting && !order.in_flight?.pending_cancel && !order.in_flight?.pending_replace;
}

export interface PositionWireRow {
  exchange: Exchange;
  tradingsymbol: string;
  product: Product;
  quantity: number;
  overnight_quantity: number;
  average_price: string;
  last_price: string;
  realised_pnl: string;
  unrealised_pnl: string;
  total_pnl: string;
}

export interface HoldingWireRow {
  exchange: Exchange;
  tradingsymbol: string;
  quantity: number;
  t1_quantity: number;
  pledged_quantity: number;
  average_price: string;
  last_price: string;
  pnl: string;
}

export interface SegmentMarginWire {
  enabled: boolean;
  available_cash: string;
  collateral: string;
  used_margin: string;
  net_available: string;
}

export interface FundsWireResponse {
  margins?: {
    equity?: SegmentMarginWire;
    commodity?: SegmentMarginWire | null;
    fetched_utc?: string;
  };
}

export interface HistorySinkHealthWire {
  queue_capacity: number;
  accepted_ticks: number;
  accepted_candles: number;
  dropped_ticks: number;
  dropped_candles: number;
  write_errors: number;
  last_error?: string | null;
}

export interface StopOrderOutcomeWire {
  internal_id: string;
  exchange: Exchange;
  tradingsymbol: string;
  state_after: OrderStateWire;
  action: string | Record<string, unknown>;
}

export interface HaltReportWire {
  account_id: string;
  mode: TradingMode;
  halt_persisted: boolean;
  purged_queued_order_ids: string[];
  preserved_protective_stop_ids: string[];
  preserved_flatten_close_ids: string[];
  order_outcomes: StopOrderOutcomeWire[];
  ledger_errors: string[];
  anchor_warnings: string[];
  halted_utc: string;
}

/** Mirrors `om_domain::MarketProtection` (serde externally tagged: `"Auto"` or `{ "Percent": "1.5" }`). */
export type MarketProtection = "Auto" | { Percent: string };

export interface IpcError {
  code: string;
  message: string;
  exit_code: number;
  detail?: unknown;
}

export interface IpcResponse<T = Record<string, unknown>> {
  schema_version: number;
  id: string;
  ok: boolean;
  exit_code: number;
  data?: T;
  error?: IpcError;
}

export interface RuntimeEnvInfo {
  account_id: string;
  is_demo: boolean;
  socket_path: string;
  config_error: string | null;
}

export interface InstrumentRow {
  instrument_token: number;
  exchange: Exchange;
  tradingsymbol: string;
  name?: string | null;
  instrument_type: string;
  segment: string;
  expiry?: string | null;
  strike?: string | null;
  lot_size: number;
  tick_size: string;
}

export interface QuoteDepthLevel {
  price: string;
  quantity: number;
  orders: number;
}

export type TickFreshness =
  | "Fresh"
  | "Stale"
  | "NoTickReceived"
  | "MarketClosed"
  | "UncertainMarketHours";

export interface QuoteSnapshot {
  exchange: Exchange;
  tradingsymbol: string;
  instrument_token: number;
  last_price: string;
  volume_traded?: number | null;
  open?: string | null;
  high?: string | null;
  low?: string | null;
  close?: string | null;
  oi?: number | null;
  freshness: TickFreshness;
  received_utc: string;
  depth_buy?: QuoteDepthLevel[];
  depth_sell?: QuoteDepthLevel[];
}

export interface CandleRecord {
  instrument_token: number;
  exchange: Exchange;
  tradingsymbol: string;
  interval: CandleInterval;
  interval_start_utc: string;
  open: string;
  high: string;
  low: string;
  close: string;
  volume: number;
  oi?: number | null;
  is_complete: boolean;
  revision: number;
}

export interface PlaceOrderParams {
  account_id: string;
  mode: TradingMode;
  exchange: Exchange;
  tradingsymbol: string;
  side: Side;
  product: Product;
  order_type: OrderType;
  validity: Validity;
  quantity: number;
  price: string | null;
  trigger_price: string | null;
  planned_stop_price: string | null;
  market_protection: MarketProtection | null;
  role: OrderRole;
  request_id: string | null;
  confirm: boolean;
  confirm_warnings: boolean;
  override_note: string | null;
}

export interface ModifyOrderParams {
  account_id: string;
  mode: TradingMode;
  internal_id: string;
  new_order_type: OrderType | null;
  new_validity: Validity | null;
  new_quantity: number | null;
  new_price: string | null;
  new_trigger_price: string | null;
  new_market_protection: MarketProtection | null;
  /** The reviewed order version. The service refuses the modify if the order has changed since. */
  expected_version: number | null;
  confirm: boolean;
  confirm_warnings: boolean;
  override_note: string | null;
}

/** Whether a modify with a lost reply is over, and why. */
export interface SettleModifyReply {
  settled: boolean;
  message: string;
  order: OrderWireRow;
}

export type IpcCommand =
  | { op: "ping" }
  | { op: "doctor"; account_id: string; mode: TradingMode }
  | { op: "session_status"; account_id: string; mode: TradingMode }
  | { op: "session_login"; account_id: string; mode: TradingMode; timeout_secs: number }
  | { op: "session_premarket"; account_id: string; mode: TradingMode }
  | { op: "session_logout"; account_id: string; mode: TradingMode }
  | {
      op: "instruments_search";
      query: string;
      exchange: Exchange | null;
      instrument_type: string | null;
      expiry: string | null;
      strike: string | null;
      limit: number;
    }
  | { op: "quote_get"; exchange: Exchange; tradingsymbol: string; include_depth: boolean }
  | { op: "quotes_batch"; instruments: Array<[Exchange, string]>; include_depth: boolean }
  | {
      op: "history_candles";
      instrument_token: number;
      interval: CandleInterval;
      from_utc: string;
      to_utc: string;
      limit: number | null;
      include_incomplete: boolean;
    }
  | { op: "history_health" }
  | ({ op: "order_place" } & PlaceOrderParams)
  | ({ op: "order_modify" } & ModifyOrderParams)
  | {
      op: "order_cancel";
      account_id: string;
      mode: TradingMode;
      internal_id: string;
      reason: string;
      confirm: boolean;
    }
  | {
      op: "order_resolve_prior_day";
      account_id: string;
      mode: TradingMode;
      internal_id: string;
      final_filled_qty: number;
      confirm: boolean;
      note: string;
    }
  | {
      op: "order_settle_modify";
      account_id: string;
      mode: TradingMode;
      internal_id: string;
      /** The native app replaces this with the version in its own record. */
      sent_version: number;
    }
  | {
      op: "order_list";
      account_id: string;
      mode: TradingMode;
      open_only: boolean;
      limit: number;
    }
  | { op: "positions"; account_id: string; mode: TradingMode }
  | { op: "holdings"; account_id: string; mode: TradingMode }
  | { op: "funds"; account_id: string; mode: TradingMode }
  | { op: "risk_status"; account_id: string; mode: TradingMode }
  | { op: "risk_halt"; account_id: string; mode: TradingMode; note: string | null }
  | { op: "risk_resume"; account_id: string; mode: TradingMode; confirm: boolean; note: string }
  | {
      op: "risk_flatten";
      account_id: string;
      mode: TradingMode;
      confirm: boolean;
      note: string | null;
      symbols: Array<[Exchange, string]> | null;
      bounded_limit_prices: Record<string, string> | null;
    }
  | { op: "risk_lock"; account_id: string; mode: TradingMode; note: string | null }
  | { op: "risk_unlock"; account_id: string; mode: TradingMode; confirm: boolean; note: string }
  | { op: "backup_create"; account_id: string; mode: TradingMode; out_path: string }
  | { op: "backup_verify"; account_id: string; mode: TradingMode; path: string }
  | { op: "reconcile_now"; account_id: string; mode: TradingMode };
