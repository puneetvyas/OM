import { invoke } from "@tauri-apps/api/core";
import {
  EXIT_CODES,
  IPC_SCHEMA_VERSION,
  type CandleRecord,
  type InstrumentRow,
  type IpcCommand,
  type IpcResponse,
  type OrderWireRow,
  type QuoteSnapshot,
  type RuntimeEnvInfo,
} from "../types/ipc";

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export function commandMayChangeOrders(cmd: IpcCommand): boolean {
  if (cmd.op === "risk_halt") return true;
  if (cmd.op === "order_cancel" || cmd.op === "risk_flatten") return cmd.confirm;
  if (cmd.op === "order_place" || cmd.op === "order_modify") return cmd.confirm;
  return false;
}

export interface OpenPanelWindowOptions {
  layoutId?: string;
  slotId?: string;
  x?: number;
  y?: number;
  width?: number;
  height?: number;
}

export interface OrderLatchWire {
  request_id: string;
  summary: string;
  status: string;
  latched_utc: string;
}

/** Native `manual_clear` result. `not_found` means a definite finish already removed the record. */
export type OrderLatchClearResult =
  | { outcome: "cleared" }
  | { outcome: "not_found" }
  | { outcome: "owned_by_other"; request_id: string };

export interface IpcClient {
  readonly isPreview: boolean;
  getEnv(): Promise<RuntimeEnvInfo>;
  call<T = Record<string, unknown>>(command: IpcCommand): Promise<IpcResponse<T>>;
  openPanelWindow(
    panelId: string,
    title: string,
    linkGroup: string,
    exchange?: string,
    symbol?: string,
    opts?: OpenPanelWindowOptions,
  ): Promise<string | null>;
  closePanelWindow(slotId: string, layoutId?: string): Promise<void>;
  registerHaltShortcut(
    accelerator: string,
    mode: "Paper" | "Live",
  ): Promise<{ ok: boolean; error?: string }>;
  /** Resolves `null` when the store has no record. Rejects on a read error. */
  getOrderLatch?(accountId: string): Promise<OrderLatchWire | null>;
  clearOrderLatch?(accountId: string, requestId: string): Promise<OrderLatchClearResult>;
}

function makeOk<T>(data: T): IpcResponse<T> {
  return {
    schema_version: IPC_SCHEMA_VERSION,
    id: crypto.randomUUID(),
    ok: true,
    exit_code: EXIT_CODES.OK,
    data,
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

function createPreviewClient(): IpcClient {
  let halted = false;
  let locked = false;
  // Seed exact daemon-shaped fixtures (incl. partial fill & Unknown{escalated:true}) per C1-5/X1-10.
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
        case "order_place":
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
            state: "Acknowledged",
            updated_utc: new Date().toISOString(),
          };
          orders = [created, ...orders];
          return makeOk({ preview: false, order: created } as T);
        case "order_list":
          return makeOk({
            account_id: command.account_id,
            mode: command.mode,
            count: orders.length,
            orders: command.open_only
              ? orders.filter((o) => o.state !== "Filled" && o.state !== "NotFilled" && o.state !== "Blocked")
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
        case "risk_flatten":
          if (command.confirm) halted = true;
          return makeOk({ preview: !command.confirm, is_halted: halted, legs: [] } as T);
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
          return makeOk({ preview: true, op: command.op } as T);
      }
    },
  };
}

function createTauriClient(): IpcClient {
  return {
    isPreview: false,
    async getEnv() {
      return invoke<RuntimeEnvInfo>("get_runtime_env");
    },
    async call<T>(command: IpcCommand): Promise<IpcResponse<T>> {
      try {
        return await invoke<IpcResponse<T>>("ipc_call", { command });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        const isDecodeErr = /deserialize|invalid args|unknown variant|missing field/i.test(msg);
        const isUnknown = !isDecodeErr && commandMayChangeOrders(command);
        const isHalt = command.op === "risk_halt";
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: crypto.randomUUID(),
          ok: false,
          exit_code: isDecodeErr
            ? EXIT_CODES.INVALID_INPUT
            : isUnknown
              ? EXIT_CODES.UNKNOWN_ORDER
              : EXIT_CODES.INFRA_ERROR,
          error: {
            code: isDecodeErr
              ? "INVALID_COMMAND_ARGS"
              : isUnknown
                ? isHalt
                  ? "HALT_OUTCOME_UNKNOWN"
                  : "UNKNOWN_ORDER_STATE"
                : "TAURI_INVOKE_FAILED",
            message: isUnknown
              ? isHalt
                ? `${msg} — HALT outcome is unconfirmed — check Risk Status and press HALT again if needed.`
                : `${msg} — DO NOT resend. Check Orders or Reconcile first.`
              : msg,
            exit_code: isDecodeErr
              ? EXIT_CODES.INVALID_INPUT
              : isUnknown
                ? EXIT_CODES.UNKNOWN_ORDER
                : EXIT_CODES.INFRA_ERROR,
          },
        };
      }
    },
    async openPanelWindow(
      panelId: string,
      title: string,
      linkGroup: string,
      exchange?: string,
      symbol?: string,
      opts?: OpenPanelWindowOptions,
    ) {
      return invoke<string>("open_panel_window", {
        panelId,
        title,
        linkGroup,
        exchange,
        symbol,
        layoutId: opts?.layoutId,
        slotId: opts?.slotId,
        x: opts?.x,
        y: opts?.y,
        width: opts?.width,
        height: opts?.height,
      });
    },
    async closePanelWindow(slotId: string, layoutId?: string) {
      await invoke("close_panel_window", { slotId, layoutId });
    },
    async registerHaltShortcut(accelerator: string, mode: "Paper" | "Live") {
      try {
        await invoke("register_halt_shortcut", { accelerator, mode });
        return { ok: true };
      } catch (err) {
        return { ok: false, error: err instanceof Error ? err.message : String(err) };
      }
    },
    async getOrderLatch(accountId: string) {
      return invoke<OrderLatchWire | null>("get_order_latch", { accountId });
    },
    async clearOrderLatch(accountId: string, requestId: string) {
      return invoke<OrderLatchClearResult>("clear_order_latch", { accountId, requestId });
    },
  };
}

export function createDefaultIpcClient(): IpcClient {
  return isTauriRuntime() ? createTauriClient() : createPreviewClient();
}
