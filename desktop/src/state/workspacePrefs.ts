import type {
  LayoutPreset,
  PanelType,
  ShortcutMap,
  ThemeMode,
  TicketDraftPrefill,
  Watchlist,
  WindowBounds,
} from "../types/workspace";
import { DEFAULT_SHORTCUTS } from "../types/workspace";

export const STORAGE_KEY = "om-desktop-state-v1";
const PREFILL_KEY_PREFIX = "om-desktop-pending-prefill-v1:";

export interface PersistedPrefs {
  theme: ThemeMode;
  activeLayoutId: string;
  customLayouts: LayoutPreset[];
  watchlists: Watchlist[];
  activeWatchlistId: string;
  shortcuts: ShortcutMap;
  /** Detached panel window bounds & effective type/link per layout ID and slot ID — SOLE source of detached state (`X1-11`, `X1-14`). */
  detachedByLayout: Record<string, Record<string, WindowBounds>>;
}

/**
 * Applies a native `om://panel-reattach` event only when it targets the currently active layout,
 * so a delayed `Destroyed` event from an inactive layout never erases its saved detached state (`X1-11`).
 */
export function applyPanelReattachEvent(
  prefs: PersistedPrefs,
  payload: { layoutId?: string; slotId: string },
): PersistedPrefs | null {
  if (!payload.slotId) return null;
  if (payload.layoutId && payload.layoutId !== prefs.activeLayoutId) {
    return null;
  }
  const layoutId = payload.layoutId || prefs.activeLayoutId;
  const layoutDetached = { ...(prefs.detachedByLayout[layoutId] || {}) };
  if (!(payload.slotId in layoutDetached)) return null;
  delete layoutDetached[payload.slotId];
  return {
    ...prefs,
    detachedByLayout: { ...prefs.detachedByLayout, [layoutId]: layoutDetached },
  };
}

/**
 * Merges geometry updates from `om://panel-bounds` into an existing detached slot entry
 * so effective `panelType` and `linkGroup` metadata are never overwritten (`X1-14`).
 */
export function applyPanelBoundsEvent(
  prefs: PersistedPrefs,
  payload: { layoutId?: string; slotId: string; x?: number; y?: number; width: number; height: number },
): PersistedPrefs | null {
  if (!payload.slotId || !Number.isFinite(payload.width) || !Number.isFinite(payload.height)) {
    return null;
  }
  const targetLayoutId = payload.layoutId || prefs.activeLayoutId;
  const layoutDetached = prefs.detachedByLayout[targetLayoutId] || {};
  const existing = layoutDetached[payload.slotId];
  if (!existing) return null;
  return {
    ...prefs,
    detachedByLayout: {
      ...prefs.detachedByLayout,
      [targetLayoutId]: {
        ...layoutDetached,
        [payload.slotId]: {
          ...existing,
          x: payload.x,
          y: payload.y,
          width: payload.width,
          height: payload.height,
        },
      },
    },
  };
}

const DEFAULT_WATCHLISTS: Watchlist[] = [
  {
    id: "wl-core",
    name: "Core Equity",
    items: [
      { exchange: "NSE", tradingsymbol: "INFY", note: "IT bellwether", group: "IT" },
      { exchange: "NSE", tradingsymbol: "TCS", note: "Defensive IT", group: "IT" },
      { exchange: "NSE", tradingsymbol: "RELIANCE", note: "Energy / Telecom", group: "Index" },
    ],
    showColumns: ["ltp", "chg", "vol", "note", "fresh"],
    sortBy: "symbol",
  },
];

export function sanitizeSlotId(raw: string): string {
  return raw.replace(/[^a-zA-Z0-9_-]/g, "");
}

export function prefillStorageKey(targetLabel: string): string {
  return `${PREFILL_KEY_PREFIX}${targetLabel}`;
}

export function readPendingPrefill(targetLabel: string): TicketDraftPrefill | null {
  try {
    const key = prefillStorageKey(targetLabel);
    const raw = localStorage.getItem(key);
    if (!raw) return null;
    return JSON.parse(raw) as TicketDraftPrefill;
  } catch {
    return null;
  }
}

export function ackPendingPrefill(targetLabel: string, nonce?: number): void {
  try {
    const key = prefillStorageKey(targetLabel);
    if (nonce !== undefined) {
      const raw = localStorage.getItem(key);
      if (raw) {
        const parsed = JSON.parse(raw) as Partial<TicketDraftPrefill>;
        if (parsed.nonce !== undefined && parsed.nonce !== nonce) return;
      }
    }
    localStorage.removeItem(key);
  } catch {
    // Ignore storage issues.
  }
}

export function computePopoutWindowLabel(popoutPanel: PanelType | null): string {
  if (typeof window !== "undefined" && popoutPanel) {
    const params = new URLSearchParams(window.location.search);
    const slot = params.get("slot");
    const layout = params.get("layout");
    if (slot && layout) return `panel-l-${sanitizeSlotId(layout)}-s-${sanitizeSlotId(slot)}`;
    if (slot) return `panel-slot-${sanitizeSlotId(slot)}`;
  }
  return "panel-order_ticket";
}

export function loadPrefs(): PersistedPrefs {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<PersistedPrefs>;
      return {
        theme: parsed.theme === "light" || parsed.theme === "high-contrast" ? parsed.theme : "dark",
        activeLayoutId: parsed.activeLayoutId || "intraday",
        customLayouts: Array.isArray(parsed.customLayouts) ? parsed.customLayouts : [],
        watchlists:
          Array.isArray(parsed.watchlists) && parsed.watchlists.length > 0
            ? parsed.watchlists
            : DEFAULT_WATCHLISTS,
        activeWatchlistId: parsed.activeWatchlistId || "wl-core",
        shortcuts: { ...DEFAULT_SHORTCUTS, ...(parsed.shortcuts || {}) },
        detachedByLayout:
          parsed.detachedByLayout && typeof parsed.detachedByLayout === "object"
            ? parsed.detachedByLayout
            : {},
      };
    }
  } catch {
    // Fall back to safe defaults on corrupted localStorage.
  }
  return {
    theme: "dark",
    activeLayoutId: "intraday",
    customLayouts: [],
    watchlists: DEFAULT_WATCHLISTS,
    activeWatchlistId: "wl-core",
    shortcuts: { ...DEFAULT_SHORTCUTS },
    detachedByLayout: {},
  };
}

export function patchPersistedPrefs(patch: Partial<PersistedPrefs>): PersistedPrefs {
  const latest = loadPrefs();
  const next = { ...latest, ...patch };
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // Ignore quota issues.
  }
  return next;
}
