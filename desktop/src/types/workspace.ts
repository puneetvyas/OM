import type { Exchange, OrderType, Product, Side, Validity } from "./ipc";

export type ThemeMode = "dark" | "light" | "high-contrast";

export type LinkGroup = "none" | "A" | "B" | "C" | "D";

export const LINK_GROUP_META: Record<LinkGroup, { label: string; symbol: string; color: string }> = {
  none: { label: "Unlinked", symbol: "○", color: "var(--muted)" },
  A: { label: "Group A", symbol: "●", color: "#3b82f6" },
  B: { label: "Group B", symbol: "◆", color: "#f59e0b" },
  C: { label: "Group C", symbol: "▲", color: "#8b5cf6" },
  D: { label: "Group D", symbol: "■", color: "#14b8a6" },
};

export type PanelType =
  | "watchlist"
  | "depth"
  | "order_ticket"
  | "blotter"
  | "chart"
  | "health";

export const PANEL_TITLES: Record<PanelType, string> = {
  watchlist: "Watchlist & Search",
  depth: "5-Level Depth",
  order_ticket: "Order Ticket",
  blotter: "Orders · Positions · Holdings · Funds",
  chart: "Price History (Preview)",
  health: "Health · Session · Controls",
};

export interface WindowBounds {
  x?: number;
  y?: number;
  width: number;
  height: number;
  panelType?: PanelType;
  linkGroup?: LinkGroup;
}

export interface PanelSlot {
  id: string;
  type: PanelType;
  linkGroup: LinkGroup;
  colSpan: number;
  rowSpan: number;
  detached?: WindowBounds | null;
}

export interface LayoutPreset {
  id: string;
  name: string;
  builtIn: boolean;
  columns: number;
  panels: PanelSlot[];
}

export interface WatchlistItem {
  exchange: Exchange;
  tradingsymbol: string;
  note: string;
  group: string;
}

export interface Watchlist {
  id: string;
  name: string;
  items: WatchlistItem[];
  showColumns: Array<"ltp" | "chg" | "vol" | "oi" | "note" | "fresh">;
  sortBy: "symbol" | "note" | "group";
}

export interface SymbolRef {
  exchange: Exchange;
  tradingsymbol: string;
  instrumentToken?: number;
}

export interface TicketDraftPrefill {
  exchange: Exchange;
  tradingsymbol: string;
  side: Side;
  quantity: string;
  orderType: OrderType;
  price: string;
  triggerPrice: string;
  product: Product;
  validity: Validity;
  nonce: number;
}

export type ShortcutAction =
  | "halt"
  | "command_palette"
  | "buy"
  | "sell"
  | "flatten"
  | "cancel_all"
  | "lock";

export type ShortcutMap = Record<ShortcutAction, string>;

export const DEFAULT_SHORTCUTS: ShortcutMap = {
  halt: "CmdOrCtrl+Shift+H",
  command_palette: "CmdOrCtrl+K",
  buy: "CmdOrCtrl+B",
  sell: "CmdOrCtrl+S",
  flatten: "CmdOrCtrl+Shift+F",
  cancel_all: "CmdOrCtrl+Shift+C",
  lock: "CmdOrCtrl+Shift+L",
};

export const BUILTIN_LAYOUTS: LayoutPreset[] = [
  {
    id: "intraday",
    name: "Intraday",
    builtIn: true,
    columns: 12,
    panels: [
      { id: "p-wl", type: "watchlist", linkGroup: "A", colSpan: 3, rowSpan: 2 },
      { id: "p-chart", type: "chart", linkGroup: "A", colSpan: 4, rowSpan: 1 },
      { id: "p-depth", type: "depth", linkGroup: "A", colSpan: 3, rowSpan: 1 },
      { id: "p-ticket", type: "order_ticket", linkGroup: "A", colSpan: 2, rowSpan: 1 },
      { id: "p-blotter", type: "blotter", linkGroup: "A", colSpan: 9, rowSpan: 1 },
    ],
  },
  {
    id: "options",
    name: "Options",
    builtIn: true,
    columns: 12,
    panels: [
      { id: "o-wl", type: "watchlist", linkGroup: "B", colSpan: 4, rowSpan: 1 },
      { id: "o-depth", type: "depth", linkGroup: "B", colSpan: 4, rowSpan: 1 },
      { id: "o-ticket", type: "order_ticket", linkGroup: "B", colSpan: 4, rowSpan: 1 },
      { id: "o-blotter", type: "blotter", linkGroup: "B", colSpan: 12, rowSpan: 1 },
    ],
  },
  {
    id: "investing",
    name: "Investing",
    builtIn: true,
    columns: 12,
    panels: [
      { id: "i-wl", type: "watchlist", linkGroup: "C", colSpan: 4, rowSpan: 1 },
      { id: "i-chart", type: "chart", linkGroup: "C", colSpan: 8, rowSpan: 1 },
      { id: "i-blotter", type: "blotter", linkGroup: "C", colSpan: 12, rowSpan: 1 },
    ],
  },
  {
    id: "strategy",
    name: "Strategy Monitoring",
    builtIn: true,
    columns: 12,
    panels: [
      { id: "s-health", type: "health", linkGroup: "none", colSpan: 6, rowSpan: 1 },
      { id: "s-depth", type: "depth", linkGroup: "D", colSpan: 6, rowSpan: 1 },
      { id: "s-blotter", type: "blotter", linkGroup: "D", colSpan: 12, rowSpan: 1 },
    ],
  },
];
