import {
  EXIT_CODES,
  IPC_SCHEMA_VERSION,
  isModifiable,
  normalizeOrderState,
  type CandleRecord,
  type InstrumentRow,
  type IpcCommand,
  type IpcResponse,
  type OrderWireRow,
  type QuoteSnapshot,
} from "../types/ipc";
import { isMultipleOf } from "./format";
import type { IpcClient } from "./ipcClient";

function makeOk<T>(data: T): IpcResponse<T> {
  return {
    schema_version: IPC_SCHEMA_VERSION,
    id: crypto.randomUUID(),
    ok: true,
    exit_code: EXIT_CODES.OK,
    data,
  };
}

function refuse<T>(exitCode: number, code: string, message: string): IpcResponse<T> {
  return {
    schema_version: IPC_SCHEMA_VERSION,
    id: crypto.randomUUID(),
    ok: false,
    exit_code: exitCode,
    error: { code, message, exit_code: exitCode },
  };
}

const PREVIEW_INSTRUMENTS: InstrumentRow[] = [
  { instrument_token: 408065, exchange: "NSE", tradingsymbol: "INFY", name: "INFOSYS", instrument_type: "EQ", segment: "NSE", lot_size: 1, tick_size: "0.05" },
  { instrument_token: 738561, exchange: "NSE", tradingsymbol: "RELIANCE", name: "RELIANCE INDUSTRIES", instrument_type: "EQ", segment: "NSE", lot_size: 1, tick_size: "0.05" },
  { instrument_token: 2953217, exchange: "NSE", tradingsymbol: "TCS", name: "TATA CONSULTANCY", instrument_type: "EQ", segment: "NSE", lot_size: 1, tick_size: "0.05" },
  { instrument_token: 555001, exchange: "NFO", tradingsymbol: "NIFTY27JAN25000CE", name: "NIFTY", instrument_type: "CE", segment: "NFO-OPT", expiry: "2027-01-28", strike: "25000", lot_size: 65, tick_size: "0.05" },
];

const PREVIEW_QUOTES: Record<string, QuoteSnapshot> = {
  "NSE:INFY": {
    exchange: "NSE",
    tradingsymbol: "INFY",
    instrument_token: 408065,
    last_price: "1524.50",
    open: "1510.00",
    high: "1531.00",
    low: "1508.50",
    close: "1512.00",
    volume_traded: 4251900,
    oi: null,
    freshness: "Fresh",
    received_utc: new Date().toISOString(),
    depth_buy: [
      { price: "1524.45", quantity: 120, orders: 4 },
      { price: "1524.40", quantity: 350, orders: 7 },
      { price: "1524.35", quantity: 500, orders: 9 },
      { price: "1524.30", quantity: 210, orders: 3 },
      { price: "1524.25", quantity: 800, orders: 11 },
    ],
    depth_sell: [
      { price: "1524.50", quantity: 90, orders: 2 },
      { price: "1524.55", quantity: 410, orders: 6 },
      { price: "1524.60", quantity: 270, orders: 5 },
      { price: "1524.65", quantity: 620, orders: 8 },
      { price: "1524.70", quantity: 950, orders: 12 },
    ],
  },
  "NSE:RELIANCE": {
    exchange: "NSE",
    tradingsymbol: "RELIANCE",
    instrument_token: 738561,
    last_price: "2812.00",
    close: "2825.50",
    volume_traded: 3182000,
    freshness: "Stale",
    received_utc: new Date(Date.now() - 12_000).toISOString(),
    depth_buy: [],
    depth_sell: [],
  },
  "NSE:TCS": {
    exchange: "NSE",
    tradingsymbol: "TCS",
    instrument_token: 2953217,
    last_price: "3910.25",
    close: "3895.00",
    volume_traded: 1120400,
    freshness: "Fresh",
    received_utc: new Date().toISOString(),
    depth_buy: [],
    depth_sell: [],
  },
};

/** The same refusal `om-core` gives for a price between ticks. */
function refuseOffTick<T>(
  exchange: string,
  tradingsymbol: string,
  prices: Array<[name: string, price: string | null | undefined]>,
): IpcResponse<T> | null {
  const tick = PREVIEW_INSTRUMENTS.find((i) => i.exchange === exchange && i.tradingsymbol === tradingsymbol)?.tick_size;
  if (!tick) return null;
  for (const [name, price] of prices) {
    if (!price || isMultipleOf(price, tick)) continue;
    return refuse(
      EXIT_CODES.INVALID_INPUT,
      "PRICE_NOT_ON_TICK",
      `${name} price ${price} is not a multiple of the ${tick} tick size for ${exchange}:${tradingsymbol}`,
    );
  }
  return null;
}

/** Sample data for the browser preview. It answers as `om-core` would, and refuses what it cannot do. */
export function createPreviewClient(): IpcClient {
  let halted = false;
  let locked = false;
  // Seed exact daemon-shaped fixtures (incl. partial fill & Unknown{escalated:true}).
  let orders: OrderWireRow[] = [
    {
      internal_id: "00000000-0000-0000-0000-000000000001",
      exchange: "NSE",
      tradingsymbol: "TCS",
      side: "Buy",
      product: "CNC",
      order_type: "Limit",
      validity: "Day",
      quantity: 10,
      filled_quantity: 4,
      price: "3900.00",
      version: 1,
      state: "PartiallyFilled",
      updated_utc: new Date().toISOString(),
    },
    {
      internal_id: "00000000-0000-0000-0000-000000000002",
      exchange: "NSE",
      tradingsymbol: "RELIANCE",
      side: "Sell",
      product: "MIS",
      order_type: "Market",
      validity: "Day",
      quantity: 5,
      filled_quantity: 0,
      price: null,
      version: 1,
      state: { Unknown: { escalated: true } },
      updated_utc: new Date().toISOString(),
    },
  ];

  return {
    isPreview: true,
    async getEnv() {
      return {
        account_id: "PAPER-DEFAULT",
        is_demo: true,
        socket_path: "browser-preview (no om-core daemon)",
        config_error: null,
      };
    },
    async openPanelWindow() {
      return null;
    },
    async closePanelWindow() {
      return;
    },
    async registerHaltShortcut() {
      return { ok: true };
    },
    async call<T>(command: IpcCommand): Promise<IpcResponse<T>> {
      switch (command.op) {
        case "ping":
          // Matches Rust `FeedHealth` string enum (`"Healthy" | "DegradedWarning" | "Unhealthy"`).
          return makeOk({
            service: "om-core-preview",
            schema_version: IPC_SCHEMA_VERSION,
            feed_health: "Healthy",
          } as T);
        case "session_status":
          return makeOk({
            session: { state: "SignedIn", mode: command.mode, account_id: command.account_id },
            kite_session: { state: "Unauthenticated" },
          } as T);
        case "instruments_search": {
          const q = command.query.trim().toUpperCase();
          const list = PREVIEW_INSTRUMENTS.filter((row) => {
            if (command.exchange && row.exchange !== command.exchange) return false;
            if (command.instrument_type && row.instrument_type !== command.instrument_type) return false;
            if (command.expiry && row.expiry !== command.expiry) return false;
            if (command.strike && row.strike !== command.strike) return false;
            if (!q) return true;
            return row.tradingsymbol.includes(q) || (row.name || "").toUpperCase().includes(q);
          }).slice(0, command.limit);
          return makeOk({ count: list.length, instruments: list } as T);
        }
        case "quote_get": {
          const key = `${command.exchange}:${command.tradingsymbol}`;
          const quote = PREVIEW_QUOTES[key];
          if (!quote) {
            return {
              schema_version: IPC_SCHEMA_VERSION,
              id: crypto.randomUUID(),
              ok: false,
              exit_code: EXIT_CODES.INVALID_INPUT,
              error: { code: "QUOTE_NOT_FOUND", message: `No preview quote for ${key}`, exit_code: 2 },
            };
          }
          return makeOk(quote as T);
        }
        case "quotes_batch": {
          if (command.instruments.length === 0 || command.instruments.length > 200) {
            return {
              schema_version: IPC_SCHEMA_VERSION,
              id: crypto.randomUUID(),
              ok: false,
              exit_code: EXIT_CODES.INVALID_INPUT,
              error: { code: "INVALID_BATCH_SIZE", message: "Batch must contain 1..=200 instruments", exit_code: 2 },
            };
          }
          const quotes: QuoteSnapshot[] = [];
          const missing: string[] = [];
          for (const [ex, sym] of command.instruments) {
            const key = `${ex}:${sym}`;
            const q = PREVIEW_QUOTES[key];
            if (q) quotes.push(q);
            else missing.push(key);
          }
          return makeOk({ quotes, missing } as T);
        }
        case "history_candles": {
          const candles: CandleRecord[] = [
            {
              instrument_token: command.instrument_token,
              exchange: "NSE" as const,
              tradingsymbol: "INFY",
              interval: command.interval,
              interval_start_utc: new Date(Date.now() - 180_000).toISOString(),
              open: "1518.00",
              high: "1522.00",
              low: "1517.50",
              close: "1521.00",
              volume: 4200,
              is_complete: true,
              revision: 0,
            },
            {
              instrument_token: command.instrument_token,
              exchange: "NSE" as const,
              tradingsymbol: "INFY",
              interval: command.interval,
              interval_start_utc: new Date(Date.now() - 120_000).toISOString(),
              open: "1521.00",
              high: "1525.00",
              low: "1520.00",
              close: "1524.50",
              volume: 5100,
              is_complete: false,
              revision: 0,
            },
          ].filter((c) => command.include_incomplete || c.is_complete);
          return makeOk({ count: candles.length, candles } as T);
        }
        case "order_place": {
          const offTick = refuseOffTick<T>(command.exchange, command.tradingsymbol, [
            ["limit", command.price],
            ["trigger", command.trigger_price],
          ]);
          if (offTick) return offTick;
          if (!command.confirm) {
            return makeOk({
              preview: true,
              risk_verdict: "Allow",
              estimated_margin: "15245.00",
              estimated_charges: "18.42",
              warnings: [],
              request_id: command.request_id,
              order: {
                exchange: command.exchange,
                tradingsymbol: command.tradingsymbol,
                side: command.side,
                quantity: command.quantity,
                order_type: command.order_type,
                validity: command.validity,
                price: command.price,
              },
            } as T);
          }
          if (halted || locked) {
            return {
              schema_version: IPC_SCHEMA_VERSION,
              id: crypto.randomUUID(),
              ok: false,
              exit_code: EXIT_CODES.BLOCKED,
              error: {
                code: halted ? "HALTED" : "TRADING_LOCKED",
                message: halted ? "Trading is halted" : "Trading is locked",
                exit_code: EXIT_CODES.BLOCKED,
              },
            };
          }
          const created: OrderWireRow = {
            internal_id: crypto.randomUUID(),
            exchange: command.exchange,
            tradingsymbol: command.tradingsymbol,
            side: command.side,
            product: command.product,
            order_type: command.order_type,
            validity: command.validity,
            quantity: command.quantity,
            filled_quantity: 0,
            price: command.price,
            trigger_price: command.trigger_price,
            version: 1,
            state: "Acknowledged",
            updated_utc: new Date().toISOString(),
          };
          orders = [created, ...orders];
          return makeOk({ preview: false, order: created } as T);
        }
        case "order_modify": {
          const order = orders.find((o) => o.internal_id === command.internal_id);
          if (!order) return refuse(EXIT_CODES.INVALID_INPUT, "ORDER_NOT_FOUND", "Order not found");
          const proposed = {
            order_type: command.new_order_type ?? order.order_type,
            validity: command.new_validity ?? order.validity,
            quantity: command.new_quantity ?? order.quantity,
            price: command.new_price ?? order.price,
            trigger_price: command.new_trigger_price ?? order.trigger_price,
          };
          const offTick = refuseOffTick<T>(order.exchange, order.tradingsymbol, [
            ["limit", proposed.price],
            ["trigger", proposed.trigger_price],
          ]);
          if (offTick) return offTick;
          if (!command.confirm) {
            return makeOk({ preview: true, action: "modify", confirm_required: true, current: order, proposed } as T);
          }
          if (locked) return refuse(EXIT_CODES.BLOCKED, "TRADING_LOCKED", "Trading is locked");
          if (command.expected_version !== null && command.expected_version !== order.version) {
            return refuse(EXIT_CODES.BLOCKED, "ORDER_CHANGED", "The order has changed since it was reviewed");
          }
          if (!isModifiable(order) || proposed.quantity <= order.filled_quantity) {
            return refuse(EXIT_CODES.BROKER_REJECTED, "REPLACE_REJECTED", "The order can no longer be changed that way");
          }
          const changed = { ...order, ...proposed, version: (order.version ?? 0) + 1, updated_utc: new Date().toISOString() };
          orders = orders.map((o) => (o === order ? changed : o));
          return makeOk({ status: "replace_accepted", internal_id: order.internal_id, order: changed } as T);
        }
        case "order_cancel": {
          const order = orders.find((o) => o.internal_id === command.internal_id);
          if (!order) return refuse(EXIT_CODES.INVALID_INPUT, "ORDER_NOT_FOUND", "Order not found");
          if (!command.confirm) {
            return makeOk({ preview: true, action: "cancel", confirm_required: true, order } as T);
          }
          if (!normalizeOrderState(order.state).isCancellable) {
            return refuse(EXIT_CODES.INFRA_ERROR, "CANCEL_BROKER_FAILED", "Cannot cancel an already terminal order");
          }
          const cancelled: OrderWireRow = {
            ...order,
            state: order.filled_quantity > 0 ? "PartiallyCancelled" : "NotFilled",
            version: (order.version ?? 0) + 1,
            broker_sub_status: "Cancelled",
            reject_reason_plain: "Cancelled by user",
            updated_utc: new Date().toISOString(),
          };
          orders = orders.map((o) => (o === order ? cancelled : o));
          return makeOk({
            status: "cancel_submitted",
            internal_id: order.internal_id,
            broker_accepted: true,
            order: cancelled,
          } as T);
        }
        case "order_list":
          return makeOk({
            account_id: command.account_id,
            mode: command.mode,
            count: orders.length,
            orders: command.open_only
              ? orders.filter((o) => normalizeOrderState(o.state).isCancellable)
              : orders,
          } as T);
        case "positions":
          return makeOk({
            account_id: command.account_id,
            mode: command.mode,
            net: [
              {
                exchange: "NSE",
                tradingsymbol: "INFY",
                product: "CNC",
                quantity: 10,
                overnight_quantity: 0,
                average_price: "1500.00",
                last_price: "1524.50",
                realised_pnl: "0.00",
                unrealised_pnl: "245.00",
                total_pnl: "245.00",
              },
            ],
            day: [],
            unsupported_count: 0,
          } as T);
        case "holdings":
          return makeOk({ holdings: [], unsupported_count: 0 } as T);
        case "funds":
          // Matches `om-core` `{ margins: { equity: { ... } } }`.
          return makeOk({
            account_id: command.account_id,
            mode: command.mode,
            margins: {
              equity: {
                enabled: true,
                available_cash: "1000000.00",
                collateral: "50000.00",
                used_margin: "15245.00",
                net_available: "1034755.00",
              },
              commodity: null,
              fetched_utc: new Date().toISOString(),
            },
          } as T);
        case "risk_status":
          return makeOk({ is_halted: halted, is_locked: locked, halt_reason: halted ? "Operator Halt" : null } as T);
        case "risk_halt":
          halted = true;
          return makeOk({
            account_id: command.account_id,
            mode: command.mode,
            halt_persisted: true,
            purged_queued_order_ids: [],
            preserved_protective_stop_ids: [],
            preserved_flatten_close_ids: [],
            order_outcomes: [],
            ledger_errors: [],
            anchor_warnings: [],
            halted_utc: new Date().toISOString(),
          } as T);
        case "risk_resume":
          if (command.confirm) halted = false;
          return makeOk({ is_halted: halted, preview: !command.confirm } as T);
        case "risk_lock":
          locked = true;
          return makeOk({ is_locked: true } as T);
        case "risk_unlock":
          if (command.confirm) locked = false;
          return makeOk({ is_locked: locked, preview: !command.confirm } as T);
        case "doctor":
          return makeOk({
            audit_chain: { ok: true, entries_checked: 12 },
            premarket: { verdict: "Ready", checks: [] },
            feed_health: "Healthy",
            history_sink: {
              queue_capacity: 4096,
              accepted_ticks: 120,
              accepted_candles: 5,
              dropped_ticks: 2,
              dropped_candles: 0,
              write_errors: 1,
              last_error: null,
            },
          } as T);
        case "session_premarket":
          return makeOk({ verdict: "Ready", checks: [] } as T);
        case "reconcile_now":
          return makeOk({ mismatches: 0, checked_utc: new Date().toISOString() } as T);
        default:
          return refuse(EXIT_CODES.INFRA_ERROR, "PREVIEW_UNSUPPORTED", "Not available in the browser preview");
      }
    },
  };
}
