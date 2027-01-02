import React, { createContext, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { emit } from "@tauri-apps/api/event";
import { ownerWindowIsAlive, registerLiveWindow, unregisterLiveWindow, windowRegistration } from "./desktopWindows";
import { subscribeUntilCleanup } from "./tauriListen";
import {
  createDefaultIpcClient,
  isTauriRuntime,
  type IpcClient,
  type OrderLatchWire,
} from "../services/ipcClient";
import type { FeedHealth, HaltReportWire, IpcResponse, RuntimeEnvInfo, TradingMode } from "../types/ipc";
import {
  BUILTIN_LAYOUTS,
  DEFAULT_SHORTCUTS,
  PANEL_TITLES,
  type LayoutPreset,
  type LinkGroup,
  type PanelSlot,
  type PanelType,
  type ShortcutAction,
  type ShortcutMap,
  type SymbolRef,
  type ThemeMode,
  type TicketDraftPrefill,
  type Watchlist,
  type WindowBounds,
} from "../types/workspace";

const STORAGE_KEY = "om-desktop-state-v1";
const PREFILL_KEY_PREFIX = "om-desktop-pending-prefill-v1:";
const LATCH_KEY_PREFIX = "om-desktop-latch-v1:";

export interface UnknownLatchEntry {
  requestId: string;
  summary: string;
  latchedUtc: string;
  status?: "in_flight" | "abandoned" | "unknown";
  ownerWindowId?: string;
  /** True only after a native read has shown this request. Until then a null read must not delete it. */
  nativeAck?: boolean;
  /** Set when this window has already seen a definite dispatch result, before cleanup. */
  dispatchSettled?: "accepted" | "refused";
}

export type LatchAcquireResult =
  | { ok: true }
  | { ok: false; error: string; existing?: UnknownLatchEntry };

function mapNativeLatch(nativeLatch: OrderLatchWire, ownerWindowId?: string): UnknownLatchEntry {
  const status =
    nativeLatch.status === "in_flight"
      ? "in_flight"
      : nativeLatch.status === "abandoned"
        ? "abandoned"
        : "unknown";
  return {
    requestId: nativeLatch.request_id,
    summary: nativeLatch.summary,
    latchedUtc: nativeLatch.latched_utc,
    status,
    ownerWindowId,
    nativeAck: true,
  };
}

function sameLatch(a: UnknownLatchEntry, b: UnknownLatchEntry): boolean {
  return (
    a.requestId === b.requestId &&
    a.summary === b.summary &&
    a.latchedUtc === b.latchedUtc &&
    a.status === b.status &&
    a.ownerWindowId === b.ownerWindowId &&
    a.nativeAck === b.nativeAck &&
    a.dispatchSettled === b.dispatchSettled
  );
}

function sameStoredLatch(a: UnknownLatchEntry | null, b: UnknownLatchEntry | null): boolean {
  if (!a || !b) return a === b;
  return sameLatch(a, b);
}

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

function sanitizeSlotId(raw: string): string {
  return raw.replace(/[^a-zA-Z0-9_-]/g, "");
}

function latchStorageKey(accountId: string): string {
  return `${LATCH_KEY_PREFIX}${accountId}`;
}

function loadLatchForAccount(accountId: string): UnknownLatchEntry | null {
  if (!accountId) return null;
  try {
    const raw = localStorage.getItem(latchStorageKey(accountId));
    if (!raw) return null;
    return JSON.parse(raw) as UnknownLatchEntry;
  } catch {
    return null;
  }
}

function saveLatchForAccount(accountId: string, entry: UnknownLatchEntry | null): void {
  if (!accountId) return;
  try {
    if (entry) localStorage.setItem(latchStorageKey(accountId), JSON.stringify(entry));
    else localStorage.removeItem(latchStorageKey(accountId));
  } catch {
    // Ignore storage issues.
  }
}

function prefillStorageKey(targetLabel: string): string {
  return `${PREFILL_KEY_PREFIX}${targetLabel}`;
}

function readPendingPrefill(targetLabel: string): TicketDraftPrefill | null {
  try {
    const key = prefillStorageKey(targetLabel);
    const raw = localStorage.getItem(key);
    if (!raw) return null;
    return JSON.parse(raw) as TicketDraftPrefill;
  } catch {
    return null;
  }
}

function ackPendingPrefill(targetLabel: string, nonce?: number): void {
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

function computePopoutWindowLabel(popoutPanel: PanelType | null): string {
  if (typeof window !== "undefined" && popoutPanel) {
    const params = new URLSearchParams(window.location.search);
    const slot = params.get("slot");
    const layout = params.get("layout");
    if (slot && layout) return `panel-l-${sanitizeSlotId(layout)}-s-${sanitizeSlotId(slot)}`;
    if (slot) return `panel-slot-${sanitizeSlotId(slot)}`;
  }
  return "panel-order_ticket";
}

function loadPrefs(): PersistedPrefs {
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

function patchPersistedPrefs(patch: Partial<PersistedPrefs>): PersistedPrefs {
  const latest = loadPrefs();
  const next = { ...latest, ...patch };
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // Ignore quota issues.
  }
  return next;
}

export interface EmergencyModalState {
  kind: "none" | "flatten" | "resume" | "unlock" | "result" | "cancel_all";
  title?: string;
  warning?: string | null;
  payload?: unknown;
}

/** Dedicated Halt alert state so Unlock/Flatten completions can NEVER overwrite a Halt warning (`C1-8`). */
export interface HaltAlertState {
  title: string;
  warning: string | null;
  payload: unknown;
}

function summarizeHaltResponse(resp: IpcResponse): HaltAlertState {
  if (!resp.ok) {
    return {
      title: `HALT Failed (exit ${resp.exit_code})`,
      warning: resp.error?.message || "Halt did not confirm completion.",
      payload: resp,
    };
  }
  const report = resp.data as unknown as Partial<HaltReportWire> | undefined;
  const warnings: string[] = [];
  if (report && report.halt_persisted === false) {
    warnings.push("HALT WAS NOT PERSISTED TO LEDGER");
  }
  if (report?.ledger_errors && report.ledger_errors.length > 0) {
    warnings.push(`${report.ledger_errors.length} ledger error(s)`);
  }
  const failedCancels = (report?.order_outcomes || []).filter(
    (o) => typeof o.action === "object" && o.action !== null && "CancelFailed" in o.action,
  );
  if (failedCancels.length > 0) {
    warnings.push(
      `${failedCancels.length} cancel(s) failed: ${failedCancels
        .map((f) => `${f.exchange}:${f.tradingsymbol}`)
        .join(", ")}`,
    );
  }
  if (warnings.length > 0) {
    return {
      title: "HALT Triggered WITH WARNINGS",
      warning: warnings.join(" · "),
      payload: resp,
    };
  }
  return { title: "HALT Triggered", warning: null, payload: resp };
}

export interface WorkspaceContextValue {
  client: IpcClient;
  env: RuntimeEnvInfo;
  envReady: boolean;
  daemonConnected: boolean | null;
  globalHaltWarning: string | null;
  mode: TradingMode;
  theme: ThemeMode;
  setTheme(theme: ThemeMode): void;
  layouts: LayoutPreset[];
  activeLayout: LayoutPreset;
  selectLayout(id: string): void;
  saveCustomLayout(name: string): void;
  deleteCustomLayout(id: string): void;
  updatePanelType(panelId: string, type: PanelType): void;
  updatePanelLink(panelId: string, linkGroup: LinkGroup): void;
  detachPanel(slot: PanelSlot): void;
  reattachPanel(slotId: string): void;
  updatePanelBounds(slotId: string, bounds: WindowBounds): void;
  linkSymbols: Record<LinkGroup, SymbolRef>;
  selectSymbol(linkGroup: LinkGroup, sym: SymbolRef): void;
  watchlists: Watchlist[];
  activeWatchlist: Watchlist;
  setActiveWatchlistId(id: string): void;
  updateWatchlists(next: Watchlist[]): void;
  shortcuts: ShortcutMap;
  /** Commits shortcut ONLY after native OS registration succeeds for `halt` (`C1-9`). */
  commitShortcut(action: ShortcutAction, value: string): Promise<{ ok: boolean; error?: string }>;
  ticketPrefill: TicketDraftPrefill | null;
  setTicketPrefill(prefill: TicketDraftPrefill | null): void;
  openOrFocusTicket(prefill: TicketDraftPrefill): void;
  riskState: { isHalted: boolean; isLocked: boolean; haltReason: string | null } | null;
  sessionState: string;
  feedHealth: FeedHealth | "Unknown" | "Unavailable";
  refreshHeaderStatus(): Promise<void>;
  triggerImmediateHalt(note?: string): Promise<IpcResponse>;
  paletteOpen: boolean;
  setPaletteOpen(open: boolean): void;
  emergencyModal: EmergencyModalState;
  setEmergencyModal(state: EmergencyModalState): void;
  haltAlert: HaltAlertState | null;
  clearHaltAlert(): void;
  /** Durable exit-7 / in-flight latch for the active account (`C1-3`, `C4-1`). */
  windowInstanceId: string;
  activeUnknownLatch: UnknownLatchEntry | null;
  tryAcquireUnknownLatch(entry: UnknownLatchEntry): LatchAcquireResult;
  updateUnknownLatch(requestId: string, status: "in_flight" | "unknown"): void;
  forceLatchUnknownOrder(entry: UnknownLatchEntry): void;
  reconcileRejectedLatch(rejectedRequestId: string): Promise<void>;
  clearUnknownLatch(expectedRequestId?: string): Promise<{ ok: boolean; error?: string }>;
  /** Records a definite dispatch result on the matching local latch before cleanup is attempted. */
  noteDispatchSettled(requestId: string, outcome: "accepted" | "refused"): void;
  /** Resolves only after this window's cross-process owner lock is held. Rejects if registration fails. */
  awaitWindowRegistration(): Promise<void>;
  /** Re-reads the native reservation. A read error keeps the local latch. */
  refreshNativeOrderLatch(): Promise<void>;
}

const WorkspaceContext = createContext<WorkspaceContextValue | null>(null);

export function WorkspaceProvider({
  children,
  clientOverride,
  isPopoutWindow = false,
  popoutPanel = null,
}: {
  children: React.ReactNode;
  clientOverride?: IpcClient;
  isPopoutWindow?: boolean;
  popoutPanel?: PanelType | null;
}) {
  const client = useMemo(() => clientOverride ?? createDefaultIpcClient(), [clientOverride]);
  const [prefs, setPrefs] = useState<PersistedPrefs>(loadPrefs);
  const [env, setEnv] = useState<RuntimeEnvInfo>({
    account_id: "",
    is_demo: false,
    socket_path: "",
    config_error: null,
  });
  const [envReady, setEnvReady] = useState(false);
  const [daemonConnected, setDaemonConnected] = useState<boolean | null>(null);
  const [globalHaltWarning, setGlobalHaltWarning] = useState<string | null>(null);
  const [mode] = useState<TradingMode>("Paper");

  const [linkSymbols, setLinkSymbols] = useState<Record<LinkGroup, SymbolRef>>(() => {
    const defaults: Record<LinkGroup, SymbolRef> = {
      none: { exchange: "NSE", tradingsymbol: "INFY", instrumentToken: 408065 },
      A: { exchange: "NSE", tradingsymbol: "INFY", instrumentToken: 408065 },
      B: { exchange: "NFO", tradingsymbol: "NIFTY27JAN25000CE", instrumentToken: 555001 },
      C: { exchange: "NSE", tradingsymbol: "TCS", instrumentToken: 2953217 },
      D: { exchange: "NSE", tradingsymbol: "RELIANCE", instrumentToken: 738561 },
    };
    if (typeof window !== "undefined") {
      const p = new URLSearchParams(window.location.search);
      const lg = p.get("link") as LinkGroup | null;
      const ex = p.get("ex") as SymbolRef["exchange"] | null;
      const sym = p.get("sym");
      if (lg && ex && sym && lg in defaults) {
        defaults[lg] = { exchange: ex, tradingsymbol: sym };
      }
    }
    return defaults;
  });

  const windowInstanceId = useMemo(() => crypto.randomUUID(), []);
  useLayoutEffect(() => {
    registerLiveWindow(windowInstanceId);
    const onLeave = () => unregisterLiveWindow(windowInstanceId);
    window.addEventListener("beforeunload", onLeave);
    window.addEventListener("pagehide", onLeave);
    return () => {
      window.removeEventListener("beforeunload", onLeave);
      window.removeEventListener("pagehide", onLeave);
      unregisterLiveWindow(windowInstanceId);
    };
  }, [windowInstanceId]);
  const accountIdRef = React.useRef(env.account_id);
  accountIdRef.current = env.account_id;
  const myWindowLabel = useMemo(
    () => (isPopoutWindow && popoutPanel === "order_ticket" ? computePopoutWindowLabel(popoutPanel) : null),
    [isPopoutWindow, popoutPanel],
  );

  // Popout ticket windows read addressed draft WITHOUT erasing it until acknowledged (`X1-14`).
  const [ticketPrefill, setTicketPrefill] = useState<TicketDraftPrefill | null>(() =>
    myWindowLabel ? readPendingPrefill(myWindowLabel) : null,
  );
  const [activeUnknownLatch, setActiveUnknownLatch] = useState<UnknownLatchEntry | null>(null);
  const startupReconciledRef = React.useRef(false);
  const boundsTimersRef = React.useRef<Map<string, number>>(new Map());
  const [riskState, setRiskState] = useState<{
    isHalted: boolean;
    isLocked: boolean;
    haltReason: string | null;
  } | null>(null);
  const [sessionState, setSessionState] = useState("Connecting");
  const [feedHealth, setFeedHealth] = useState<FeedHealth | "Unknown" | "Unavailable">("Unknown");
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [emergencyModal, setEmergencyModal] = useState<EmergencyModalState>({ kind: "none" });
  const [haltAlert, setHaltAlert] = useState<HaltAlertState | null>(null);
  const [panelOverrides, setPanelOverrides] = useState<
    Record<string, { type?: PanelType; linkGroup?: LinkGroup }>
  >({});

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", prefs.theme);
  }, [prefs.theme]);

  useEffect(() => {
    const accountId = env.account_id;
    if (!accountId) {
      setActiveUnknownLatch(null);
      return;
    }
    setActiveUnknownLatch(loadLatchForAccount(accountId));
  }, [env.account_id]);

  useEffect(() => {
    const onStorage = (ev: StorageEvent) => {
      if (ev.key === STORAGE_KEY) {
        setPrefs(loadPrefs());
      } else if (env.account_id && ev.key === latchStorageKey(env.account_id)) {
        setActiveUnknownLatch(loadLatchForAccount(env.account_id));
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [env.account_id]);

  useEffect(() => {
    let active = true;
    client
      .getEnv()
      .then((info) => {
        if (!active) return;
        setEnv(info);
        setEnvReady(!info.config_error && Boolean(info.account_id));
      })
      .catch((err) => {
        if (!active) return;
        setEnv({
          account_id: "",
          is_demo: false,
          socket_path: "",
          config_error: err instanceof Error ? err.message : String(err),
        });
        setEnvReady(false);
      });
    return () => {
      active = false;
    };
  }, [client]);

  const refreshHeaderStatus = useCallback(async () => {
    if (!envReady || !env.account_id) return;
    const [ping, risk, sess] = await Promise.all([
      client.call<{ feed_health?: FeedHealth }>({ op: "ping" }),
      client.call<{ is_halted?: boolean; is_locked?: boolean; halt_reason?: string | null }>({
        op: "risk_status",
        account_id: env.account_id,
        mode,
      }),
      client.call<{ session?: { state?: string } }>({
        op: "session_status",
        account_id: env.account_id,
        mode,
      }),
    ]);

    setDaemonConnected(ping.ok || risk.ok || sess.ok);
    if (ping.ok && typeof ping.data?.feed_health === "string") setFeedHealth(ping.data.feed_health);
    else if (!ping.ok) setFeedHealth("Unavailable");

    if (risk.ok && risk.data) {
      setRiskState({
        isHalted: Boolean(risk.data.is_halted),
        isLocked: Boolean(risk.data.is_locked),
        haltReason: risk.data.halt_reason ?? null,
      });
    } else {
      setRiskState(null);
    }

    if (sess.ok && sess.data?.session?.state) setSessionState(sess.data.session.state);
    else setSessionState("Unavailable");
  }, [client, envReady, env.account_id, mode]);

  useEffect(() => {
    if (!envReady) return;
    void refreshHeaderStatus();
    const timer = window.setInterval(() => {
      void refreshHeaderStatus();
    }, 3000);
    return () => window.clearInterval(timer);
  }, [envReady, refreshHeaderStatus]);

  useEffect(() => {
    if (!envReady || isPopoutWindow) return;
    let active = true;
    void client.registerHaltShortcut(prefs.shortcuts.halt, mode).then((res) => {
      if (!active) return;
      if (!res.ok) {
        setGlobalHaltWarning(`Global Halt shortcut not armed: ${res.error || "OS rejected binding"}`);
      } else {
        setGlobalHaltWarning(null);
      }
    });
    return () => {
      active = false;
    };
  }, [client, envReady, isPopoutWindow, prefs.shortcuts.halt, mode]);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    const stopHalt = subscribeUntilCleanup<IpcResponse>("om://global-halt", (event) => {
      setHaltAlert(summarizeHaltResponse(event.payload));
      void refreshHeaderStatus();
    });

    const stopLink = subscribeUntilCleanup<{ linkGroup: LinkGroup; symbol: SymbolRef }>("om://link-symbol", (event) => {
      setLinkSymbols((prev) => ({ ...prev, [event.payload.linkGroup]: event.payload.symbol }));
    });

    let stopBounds: (() => void) | undefined;
    let stopReattach: (() => void) | undefined;
    if (!isPopoutWindow) {
      stopBounds = subscribeUntilCleanup<{
        layoutId?: string;
        slotId: string;
        x?: number;
        y?: number;
        width: number;
        height: number;
      }>("om://panel-bounds", (event) => {
        const key = `${event.payload.layoutId ?? ""}:${event.payload.slotId}`;
        const existing = boundsTimersRef.current.get(key);
        if (existing !== undefined) window.clearTimeout(existing);
        // Debounce bounds persistence so window drags do not spam localStorage writes (`C4-3`),
        // and merge geometry into existing metadata so `panelType`/`linkGroup` survive (`X1-14`).
        // Each layout and slot keeps its own timer so one window cannot drop another's position.
        const timer = window.setTimeout(() => {
          boundsTimersRef.current.delete(key);
          const latest = loadPrefs();
          const updated = applyPanelBoundsEvent(latest, event.payload);
          if (!updated) return;
          setPrefs(patchPersistedPrefs({ detachedByLayout: updated.detachedByLayout }));
        }, 200);
        boundsTimersRef.current.set(key, timer);
      });

      stopReattach = subscribeUntilCleanup<{ layoutId?: string; slotId: string }>("om://panel-reattach", (event) => {
        const latest = loadPrefs();
        const updated = applyPanelReattachEvent(latest, event.payload);
        if (!updated) return;
        setPrefs(patchPersistedPrefs({ detachedByLayout: updated.detachedByLayout }));
      });
    }

    const stopLatch = subscribeUntilCleanup("om://unknown-latch", () => {
      setActiveUnknownLatch(env.account_id ? loadLatchForAccount(env.account_id) : null);
    });

    const stopPrefill = myWindowLabel
      ? subscribeUntilCleanup<{ targetLabel: string; prefill: TicketDraftPrefill }>(
          "om://ticket-prefill",
          (event) => {
            if (event.payload.targetLabel !== myWindowLabel) return;
            setTicketPrefill(event.payload.prefill);
            ackPendingPrefill(myWindowLabel, event.payload.prefill.nonce);
          },
          () => {
            // Re-check pending storage AFTER listener registration to close startup race window (`X1-14`).
            const pending = readPendingPrefill(myWindowLabel);
            if (!pending) return;
            setTicketPrefill(pending);
            ackPendingPrefill(myWindowLabel, pending.nonce);
          },
        )
      : undefined;

    return () => {
      for (const timer of boundsTimersRef.current.values()) window.clearTimeout(timer);
      boundsTimersRef.current.clear();
      stopHalt();
      stopLink();
      stopPrefill?.();
      stopBounds?.();
      stopReattach?.();
      stopLatch();
    };
  }, [isPopoutWindow, myWindowLabel, env.account_id, refreshHeaderStatus]);

  // Acknowledge initial mount prefill in non-Tauri / Vitest popout environments too (`X1-14`).
  useEffect(() => {
    if (myWindowLabel && ticketPrefill) {
      ackPendingPrefill(myWindowLabel, ticketPrefill.nonce);
    }
  }, [myWindowLabel, ticketPrefill]);

  const triggerImmediateHalt = useCallback(
    async (note = "Operator pressed HALT") => {
      if (!envReady || !env.account_id) {
        const errResp: IpcResponse = {
          schema_version: 1,
          id: crypto.randomUUID(),
          ok: false,
          exit_code: 2,
          error: { code: "ACCOUNT_NOT_READY", message: env.config_error || "Account not resolved yet", exit_code: 2 },
        };
        setHaltAlert({ title: "HALT Blocked", warning: errResp.error!.message, payload: errResp });
        return errResp;
      }
      const resp = await client.call({
        op: "risk_halt",
        account_id: env.account_id,
        mode,
        note,
      });
      setHaltAlert(summarizeHaltResponse(resp));
      void refreshHeaderStatus();
      return resp;
    },
    [client, envReady, env.account_id, env.config_error, mode, refreshHeaderStatus],
  );

  const layouts = useMemo(() => [...BUILTIN_LAYOUTS, ...prefs.customLayouts], [prefs.customLayouts]);
  const activeLayout = useMemo(() => {
    const base = layouts.find((l) => l.id === prefs.activeLayoutId) ?? BUILTIN_LAYOUTS[0];
    const detachedMap = prefs.detachedByLayout[base.id] || {};
    return {
      ...base,
      panels: base.panels.map((p) => {
        const ov = panelOverrides[p.id];
        // `detachedByLayout` is the SOLE source of detached state (`X1-11`).
        const detached = detachedMap[p.id] ?? null;
        return {
          ...p,
          type: ov?.type ?? p.type,
          linkGroup: ov?.linkGroup ?? p.linkGroup,
          detached,
        };
      }),
    };
  }, [layouts, prefs.activeLayoutId, prefs.detachedByLayout, panelOverrides]);

  // Shared window reconciliation helper used by startup, selectLayout, and deleteCustomLayout (`C4-2`, `X1-11`).
  const reconcileDetachedWindows = useCallback(
    (prevLayoutId: string | null, targetLayout: LayoutPreset, detachedByLayout: Record<string, Record<string, WindowBounds>>) => {
      if (client.isPreview) return;
      if (prevLayoutId && prevLayoutId !== targetLayout.id) {
        const prevDetached = detachedByLayout[prevLayoutId] || {};
        for (const oldSlotId of Object.keys(prevDetached)) {
          void client.closePanelWindow(oldSlotId, prevLayoutId);
        }
      }
      const nextDetached = detachedByLayout[targetLayout.id] || {};
      for (const p of targetLayout.panels) {
        const bounds = nextDetached[p.id];
        if (!bounds) continue;
        const effType = bounds.panelType ?? p.type;
        const effLink = bounds.linkGroup ?? p.linkGroup;
        const sym = linkSymbols[effLink];
        void client.openPanelWindow(
          effType,
          `OM — ${PANEL_TITLES[effType]}`,
          effLink,
          sym.exchange,
          sym.tradingsymbol,
          { layoutId: targetLayout.id, slotId: p.id, ...bounds },
        );
      }
    },
    [client, linkSymbols],
  );

  // Restore detached windows belonging to the active layout on startup (`X1-11`).
  useEffect(() => {
    if (!envReady || isPopoutWindow || client.isPreview || startupReconciledRef.current) return;
    startupReconciledRef.current = true;
    const latest = loadPrefs();
    const target =
      [...BUILTIN_LAYOUTS, ...latest.customLayouts].find((l) => l.id === latest.activeLayoutId) ??
      BUILTIN_LAYOUTS[0];
    reconcileDetachedWindows(null, target, latest.detachedByLayout);
  }, [envReady, isPopoutWindow, client.isPreview, reconcileDetachedWindows]);

  const activeWatchlist =
    prefs.watchlists.find((w) => w.id === prefs.activeWatchlistId) ?? prefs.watchlists[0];

  const selectSymbol = useCallback((linkGroup: LinkGroup, sym: SymbolRef) => {
    setLinkSymbols((prev) => ({ ...prev, [linkGroup]: sym }));
    if (isTauriRuntime()) {
      void emit("om://link-symbol", { linkGroup, symbol: sym });
    }
  }, []);

  // Determine whether a ticket is docked in the CURRENT window (`X1-14`).
  const hasTicketHere = isPopoutWindow
    ? popoutPanel === "order_ticket"
    : activeLayout.panels.some((p) => p.type === "order_ticket" && !p.detached);

  const openOrFocusTicket = useCallback(
    (prefill: TicketDraftPrefill) => {
      if (hasTicketHere) {
        setTicketPrefill(prefill);
        return;
      }
      if (!client.isPreview) {
        // Always resolve the active layout's detached ticket from EVERY source window (`X1-14`).
        const latest = loadPrefs();
        const layout =
          [...BUILTIN_LAYOUTS, ...latest.customLayouts].find((l) => l.id === latest.activeLayoutId) ??
          BUILTIN_LAYOUTS[0];
        const detachedMap = latest.detachedByLayout[layout.id] || {};
        // Resolve detached ticket using effective persisted panelType so converted slots are found (`X1-14`).
        const detachedTicket = layout.panels.find((p) => {
          const entry = detachedMap[p.id];
          if (!entry) return false;
          return (entry.panelType ?? p.type) === "order_ticket";
        });
        const detachedBounds = detachedTicket ? detachedMap[detachedTicket.id] : undefined;
        const targetLabel = detachedTicket
          ? `panel-l-${sanitizeSlotId(layout.id)}-s-${sanitizeSlotId(detachedTicket.id)}`
          : "panel-order_ticket";
        try {
          localStorage.setItem(prefillStorageKey(targetLabel), JSON.stringify(prefill));
        } catch {
          // Ignore quota issues.
        }
        if (isTauriRuntime()) {
          void emit("om://ticket-prefill", { targetLabel, prefill });
        }
        void client.openPanelWindow(
          "order_ticket",
          "OM — Order Ticket",
          detachedBounds?.linkGroup ?? detachedTicket?.linkGroup ?? "A",
          prefill.exchange,
          prefill.tradingsymbol,
          detachedTicket && detachedBounds
            ? { layoutId: layout.id, slotId: detachedTicket.id, ...detachedBounds }
            : undefined,
        );
      } else {
        setTicketPrefill(prefill);
        setPanelOverrides({});
        setPrefs(patchPersistedPrefs({ activeLayoutId: "intraday" }));
      }
    },
    [hasTicketHere, client],
  );

  const detachPanel = useCallback(
    (slot: PanelSlot) => {
      const latest = loadPrefs();
      const layoutId = activeLayout.id;
      const existing = latest.detachedByLayout[layoutId]?.[slot.id] ?? slot.detached;
      const bounds: WindowBounds = existing
        ? { ...existing, panelType: slot.type, linkGroup: slot.linkGroup }
        : { width: 760, height: 580, panelType: slot.type, linkGroup: slot.linkGroup };
      const nextDetached = {
        ...latest.detachedByLayout,
        [layoutId]: { ...(latest.detachedByLayout[layoutId] || {}), [slot.id]: bounds },
      };
      setPrefs(patchPersistedPrefs({ detachedByLayout: nextDetached }));
      const sym = linkSymbols[slot.linkGroup];
      void client.openPanelWindow(
        slot.type,
        `OM — ${PANEL_TITLES[slot.type]}`,
        slot.linkGroup,
        sym.exchange,
        sym.tradingsymbol,
        { layoutId, slotId: slot.id, ...bounds },
      );
    },
    [activeLayout.id, linkSymbols, client],
  );

  const reattachPanel = useCallback(
    (slotId: string) => {
      const latest = loadPrefs();
      const layoutId = activeLayout.id;
      const layoutDetached = { ...(latest.detachedByLayout[layoutId] || {}) };
      delete layoutDetached[slotId];
      setPrefs(
        patchPersistedPrefs({
          detachedByLayout: { ...latest.detachedByLayout, [layoutId]: layoutDetached },
        }),
      );
      if (!client.isPreview) {
        void client.closePanelWindow(slotId, layoutId);
      }
    },
    [activeLayout.id, client],
  );

  const updatePanelBounds = useCallback(
    (slotId: string, bounds: WindowBounds) => {
      const latest = loadPrefs();
      const updated = applyPanelBoundsEvent(latest, { layoutId: activeLayout.id, slotId, ...bounds });
      if (!updated) return;
      setPrefs(patchPersistedPrefs({ detachedByLayout: updated.detachedByLayout }));
    },
    [activeLayout.id],
  );

  // Only persist Halt shortcut AFTER native OS registration succeeds (`C1-9`).
  const commitShortcut = useCallback(
    async (action: ShortcutAction, value: string): Promise<{ ok: boolean; error?: string }> => {
      if (action === "halt") {
        const reg = await client.registerHaltShortcut(value, mode);
        if (!reg.ok) {
          setGlobalHaltWarning(
            `Could not bind '${value}' (${reg.error || "OS rejected"}); keeping '${prefs.shortcuts.halt}' active.`,
          );
          return {
            ok: false,
            error: `OS rejected '${value}'; keeping '${prefs.shortcuts.halt}' active (${reg.error || "error"})`,
          };
        }
        setGlobalHaltWarning(null);
      }
      const latest = loadPrefs();
      setPrefs(patchPersistedPrefs({ shortcuts: { ...latest.shortcuts, [action]: value } }));
      return { ok: true };
    },
    [client, mode, prefs.shortcuts.halt],
  );

  // Atomic fail-closed reservation: refuses if storage fails OR another request already holds it (`C1-3`, `C4-1`).
  const tryAcquireUnknownLatch = useCallback(
    (entry: UnknownLatchEntry): LatchAcquireResult => {
      if (!env.account_id) return { ok: false, error: "Account not resolved yet" };
      const existing = loadLatchForAccount(env.account_id);
      if (existing && existing.requestId !== entry.requestId) {
        setActiveUnknownLatch(existing);
        return {
          ok: false,
          error: `Another unresolved order (${existing.summary}, req=${existing.requestId}) already holds the dispatch lock.`,
          existing,
        };
      }
      const ownedEntry: UnknownLatchEntry = {
        ...entry,
        ownerWindowId: windowInstanceId,
        nativeAck: false,
      };
      try {
        localStorage.setItem(latchStorageKey(env.account_id), JSON.stringify(ownedEntry));
        const verify = loadLatchForAccount(env.account_id);
        if (!verify || verify.requestId !== ownedEntry.requestId) {
          return { ok: false, error: "Order reservation verification failed (concurrent write detected)." };
        }
      } catch (err) {
        return {
          ok: false,
          error: `Could not persist durable order reservation (${err instanceof Error ? err.message : String(err)}); order NOT sent.`,
        };
      }
      setActiveUnknownLatch(ownedEntry);
      if (isTauriRuntime()) {
        void emit("om://unknown-latch", { accountId: env.account_id, latched: true });
      }
      return { ok: true };
    },
    [env.account_id, windowInstanceId],
  );

  const updateUnknownLatch = useCallback(
    (requestId: string, status: "in_flight" | "unknown") => {
      if (!env.account_id) return;
      const existing = loadLatchForAccount(env.account_id);
      if (!existing || existing.requestId !== requestId) return;
      const updated: UnknownLatchEntry = { ...existing, status };
      saveLatchForAccount(env.account_id, updated);
      setActiveUnknownLatch(updated);
      if (isTauriRuntime()) {
        void emit("om://unknown-latch", { accountId: env.account_id, latched: true });
      }
    },
    [env.account_id],
  );

  // Unconditionally persists an exit-7 unknown-outcome latch even if localStorage was overwritten (`C1-3`).
  const forceLatchUnknownOrder = useCallback(
    (entry: UnknownLatchEntry) => {
      if (!env.account_id) return;
      const ownedEntry: UnknownLatchEntry = { ...entry, status: "unknown", ownerWindowId: windowInstanceId };
      saveLatchForAccount(env.account_id, ownedEntry);
      setActiveUnknownLatch(ownedEntry);
      if (isTauriRuntime()) {
        void emit("om://unknown-latch", { accountId: env.account_id, latched: true });
      }
    },
    [env.account_id, windowInstanceId],
  );

  // Replaces a rejected optimistic local latch with the authoritative native holder (`X6-1`),
  // never erasing an unrelated request's latch.
  const reconcileRejectedLatch = useCallback(
    async (rejectedRequestId: string) => {
      const accountId = env.account_id;
      if (!accountId) return;
      if (client.getOrderLatch) {
        try {
          const nativeLatch = await client.getOrderLatch(accountId);
          if (nativeLatch) {
            const local = loadLatchForAccount(accountId);
            const ownerWindowId =
              local?.requestId === nativeLatch.request_id ? local.ownerWindowId : undefined;
            const mapped = mapNativeLatch(nativeLatch, ownerWindowId);
            saveLatchForAccount(accountId, mapped);
            setActiveUnknownLatch(mapped);
            return;
          }
        } catch {
          // Fall through to local cleanup of ONLY the rejected optimistic entry.
        }
      }
      const local = loadLatchForAccount(accountId);
      if (local && local.requestId === rejectedRequestId) {
        saveLatchForAccount(accountId, null);
        setActiveUnknownLatch(null);
      } else {
        setActiveUnknownLatch(local);
      }
    },
    [env.account_id, client],
  );

  // Clears the matching local latch when native confirms `cleared` or `not_found`.
  // `not_found` is success: a definite finish already removed the reservation (`C1-3`).
  // Refuses `owned_by_other`, a live dispatch, and read/write errors (`C6-1`, `X7-1`).
  const clearUnknownLatch = useCallback(
    async (expectedRequestId?: string): Promise<{ ok: boolean; error?: string }> => {
      const accountId = env.account_id;
      if (!accountId) return { ok: false, error: "Account not resolved yet" };
      if (expectedRequestId && client.clearOrderLatch) {
        try {
          const cleared = await client.clearOrderLatch(accountId, expectedRequestId);
          if (cleared.outcome === "owned_by_other") {
            return {
              ok: false,
              error: "Native latch belongs to a different request or could not be cleared.",
            };
          }
        } catch (err) {
          return {
            ok: false,
            error: `Failed to clear native order latch: ${err instanceof Error ? err.message : String(err)}`,
          };
        }
      }
      const existing = loadLatchForAccount(accountId);
      if (existing && expectedRequestId && existing.requestId !== expectedRequestId) {
        return { ok: false, error: "Stored latch belongs to a different request" };
      }
      saveLatchForAccount(accountId, null);
      setActiveUnknownLatch(null);
      if (isTauriRuntime()) {
        void emit("om://unknown-latch", { accountId, latched: false });
      }
      return { ok: true };
    },
    [env.account_id, client],
  );

  // Records the daemon's definite result before cleanup. A later empty native read can then
  // release this latch even while this window is still open (`X11-1`).
  const awaitWindowRegistration = useCallback(
    () => windowRegistration(windowInstanceId),
    [windowInstanceId],
  );

  const noteDispatchSettled = useCallback((requestId: string, outcome: "accepted" | "refused") => {
    const accountId = accountIdRef.current;
    if (!accountId) return;
    const existing = loadLatchForAccount(accountId);
    if (!existing || existing.requestId !== requestId) return;
    const updated: UnknownLatchEntry = { ...existing, dispatchSettled: outcome };
    saveLatchForAccount(accountId, updated);
    setActiveUnknownLatch(updated);
  }, []);

  // Native record wins when present. A read error keeps the local latch. A null store releases
  // `in_flight` only when this window already saw that native record, the dispatch result was
  // recorded, or the owner window is gone. `unknown` and `abandoned` stay until the operator clears them.
  const refreshNativeOrderLatch = useCallback(async () => {
    const accountId = accountIdRef.current;
    if (!accountId || !client.getOrderLatch) return;
    // A read that started against an older latch must not clobber a reservation written while it was in flight.
    const observed = loadLatchForAccount(accountId);
    let nativeLatch: OrderLatchWire | null;
    try {
      nativeLatch = await client.getOrderLatch(accountId);
    } catch {
      return;
    }
    if (accountIdRef.current !== accountId) return;
    const current = loadLatchForAccount(accountId);
    if (!sameStoredLatch(observed, current)) return;
    const releaseLocal = () => {
      saveLatchForAccount(accountId, null);
      setActiveUnknownLatch(null);
      if (isTauriRuntime()) {
        void emit("om://unknown-latch", { accountId, latched: false });
      }
    };
    if (nativeLatch) {
      const ownerWindowId =
        current?.requestId === nativeLatch.request_id ? current.ownerWindowId : undefined;
      const mapped = mapNativeLatch(nativeLatch, ownerWindowId);
      if (!current || !sameLatch(current, mapped)) {
        saveLatchForAccount(accountId, mapped);
        if (isTauriRuntime()) {
          void emit("om://unknown-latch", { accountId, latched: true });
        }
      }
      setActiveUnknownLatch(mapped);
      return;
    }
    if (!current) return;
    if (current.dispatchSettled || (current.status === "in_flight" && current.nativeAck)) {
      releaseLocal();
      return;
    }
    if (current.status !== "in_flight") return;
    if (await ownerWindowIsAlive(current.ownerWindowId)) return;
    if (accountIdRef.current !== accountId) return;
    if (!sameStoredLatch(current, loadLatchForAccount(accountId))) return;
    releaseLocal();
  }, [client]);

  useEffect(() => {
    if (!env.account_id) return;
    void refreshNativeOrderLatch();
  }, [env.account_id, refreshNativeOrderLatch]);

  useEffect(() => {
    const onFocus = () => {
      void refreshNativeOrderLatch();
    };
    const onVisible = () => {
      if (document.visibilityState === "visible") onFocus();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [refreshNativeOrderLatch]);

  const value: WorkspaceContextValue = {
    client,
    env,
    envReady,
    daemonConnected,
    globalHaltWarning,
    mode,
    theme: prefs.theme,
    setTheme: (theme) => setPrefs(patchPersistedPrefs({ theme })),
    layouts,
    activeLayout,
    selectLayout: (id) => {
      setPanelOverrides({});
      const latest = loadPrefs();
      const prevId = latest.activeLayoutId;
      const target = [...BUILTIN_LAYOUTS, ...latest.customLayouts].find((l) => l.id === id) ?? BUILTIN_LAYOUTS[0];
      setPrefs(patchPersistedPrefs({ activeLayoutId: id }));
      reconcileDetachedWindows(prevId, target, latest.detachedByLayout);
    },
    saveCustomLayout: (name) => {
      const clean = name.trim();
      if (!clean) return;
      const id = `custom-${Date.now()}`;
      // Strip `detached` from saved panel slots so `detachedByLayout` is the sole authority (`X1-11`).
      const saved: LayoutPreset = {
        ...activeLayout,
        id,
        name: clean,
        builtIn: false,
        panels: activeLayout.panels.map(({ detached: _d, ...rest }) => rest),
      };
      const seededDetached: Record<string, WindowBounds> = {};
      for (const p of activeLayout.panels) {
        if (p.detached) seededDetached[p.id] = { ...p.detached };
      }
      setPanelOverrides({});
      const latest = loadPrefs();
      const prevId = latest.activeLayoutId;
      const nextDetachedByLayout = { ...latest.detachedByLayout, [id]: seededDetached };
      setPrefs(
        patchPersistedPrefs({
          customLayouts: [...latest.customLayouts, saved],
          activeLayoutId: id,
          detachedByLayout: nextDetachedByLayout,
        }),
      );
      reconcileDetachedWindows(prevId, saved, nextDetachedByLayout);
    },
    deleteCustomLayout: (id) => {
      const latest = loadPrefs();
      const prevId = latest.activeLayoutId;
      const nextDetached = { ...latest.detachedByLayout };
      delete nextDetached[id];
      const nextActiveId = prevId === id ? "intraday" : prevId;
      setPrefs(
        patchPersistedPrefs({
          customLayouts: latest.customLayouts.filter((l) => l.id !== id),
          activeLayoutId: nextActiveId,
          detachedByLayout: nextDetached,
        }),
      );
      if (prevId === id) {
        reconcileDetachedWindows(prevId, BUILTIN_LAYOUTS[0], latest.detachedByLayout);
      }
    },
    updatePanelType: (panelId, type) =>
      setPanelOverrides((prev) => ({ ...prev, [panelId]: { ...prev[panelId], type } })),
    updatePanelLink: (panelId, linkGroup) =>
      setPanelOverrides((prev) => ({ ...prev, [panelId]: { ...prev[panelId], linkGroup } })),
    detachPanel,
    reattachPanel,
    updatePanelBounds,
    linkSymbols,
    selectSymbol,
    watchlists: prefs.watchlists,
    activeWatchlist,
    setActiveWatchlistId: (id) => setPrefs(patchPersistedPrefs({ activeWatchlistId: id })),
    updateWatchlists: (next) => setPrefs(patchPersistedPrefs({ watchlists: next })),
    shortcuts: prefs.shortcuts,
    commitShortcut,
    ticketPrefill,
    setTicketPrefill,
    openOrFocusTicket,
    riskState,
    sessionState,
    feedHealth,
    refreshHeaderStatus,
    triggerImmediateHalt,
    paletteOpen,
    setPaletteOpen,
    emergencyModal,
    setEmergencyModal,
    haltAlert,
    clearHaltAlert: () => setHaltAlert(null),
    windowInstanceId,
    activeUnknownLatch,
    tryAcquireUnknownLatch,
    updateUnknownLatch,
    forceLatchUnknownOrder,
    reconcileRejectedLatch,
    clearUnknownLatch,
    noteDispatchSettled,
    awaitWindowRegistration,
    refreshNativeOrderLatch,
  };

  return <WorkspaceContext.Provider value={value}>{children}</WorkspaceContext.Provider>;
}

export function useWorkspace(): WorkspaceContextValue {
  const ctx = useContext(WorkspaceContext);
  if (!ctx) throw new Error("useWorkspace must be used inside WorkspaceProvider");
  return ctx;
}
