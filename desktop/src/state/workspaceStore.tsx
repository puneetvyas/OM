import { createContext, useContext, useEffect, useLayoutEffect, useMemo, type ReactNode } from "react";
import { registerLiveWindow, unregisterLiveWindow } from "./desktopWindows";
import { subscribeUntilCleanup } from "./tauriListen";
import { createDefaultIpcClient, isTauriRuntime, type IpcClient } from "../services/ipcClient";
import { latchStorageKey, loadLatchForAccount, type LatchAcquireResult, type UnknownLatchEntry } from "../services/orderDispatch";
import type { FeedHealth, IpcResponse, RuntimeEnvInfo, TradingMode } from "../types/ipc";
import {
  BUILTIN_LAYOUTS,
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
import { summarizeHaltResponse, useDaemonStatus, type EmergencyModalState, type HaltAlertState } from "./daemonStatus";
import { useOrderReservation } from "./orderReservation";
import { useWorkspaceLayout } from "./workspaceLayout";
import {
  ackPendingPrefill,
  applyPanelBoundsEvent,
  applyPanelReattachEvent,
  loadPrefs,
  patchPersistedPrefs,
  readPendingPrefill,
  STORAGE_KEY,
  type PersistedPrefs,
} from "./workspacePrefs";

export type { LatchAcquireResult, UnknownLatchEntry };
export type { EmergencyModalState, HaltAlertState };
export type { PersistedPrefs };
export { applyPanelBoundsEvent, applyPanelReattachEvent };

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

/**
 * Composes preferences, daemon status, and the order latch.
 * Effects stay here, in this order. Moving one into a hook would run it at a different time.
 */
export function WorkspaceProvider({
  children,
  clientOverride,
  isPopoutWindow = false,
  popoutPanel = null,
}: {
  children: ReactNode;
  clientOverride?: IpcClient;
  isPopoutWindow?: boolean;
  popoutPanel?: PanelType | null;
}) {
  const client = useMemo(() => clientOverride ?? createDefaultIpcClient(), [clientOverride]);
  const {
    env,
    setEnv,
    envReady,
    setEnvReady,
    daemonConnected,
    globalHaltWarning,
    setGlobalHaltWarning,
    mode,
    riskState,
    sessionState,
    feedHealth,
    emergencyModal,
    setEmergencyModal,
    haltAlert,
    setHaltAlert,
    refreshHeaderStatus,
    triggerImmediateHalt,
  } = useDaemonStatus(client);
  const {
    windowInstanceId,
    activeUnknownLatch,
    setActiveUnknownLatch,
    tryAcquireUnknownLatch,
    updateUnknownLatch,
    forceLatchUnknownOrder,
    reconcileRejectedLatch,
    clearUnknownLatch,
    noteDispatchSettled,
    awaitWindowRegistration,
    refreshNativeOrderLatch,
  } = useOrderReservation(client, env.account_id);
  const {
    prefs,
    setPrefs,
    linkSymbols,
    setLinkSymbols,
    ticketPrefill,
    setTicketPrefill,
    paletteOpen,
    setPaletteOpen,
    boundsTimersRef,
    startupReconciledRef,
    myWindowLabel,
    layouts,
    activeLayout,
    activeWatchlist,
    reconcileDetachedWindows,
    setTheme,
    selectLayout,
    saveCustomLayout,
    deleteCustomLayout,
    updatePanelType,
    updatePanelLink,
    detachPanel,
    reattachPanel,
    updatePanelBounds,
    selectSymbol,
    setActiveWatchlistId,
    updateWatchlists,
    commitShortcut,
    openOrFocusTicket,
  } = useWorkspaceLayout({
    client,
    isPopoutWindow,
    popoutPanel,
    mode,
    setGlobalHaltWarning,
  });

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
    setTheme,
    layouts,
    activeLayout,
    selectLayout,
    saveCustomLayout,
    deleteCustomLayout,
    updatePanelType,
    updatePanelLink,
    detachPanel,
    reattachPanel,
    updatePanelBounds,
    linkSymbols,
    selectSymbol,
    watchlists: prefs.watchlists,
    activeWatchlist,
    setActiveWatchlistId,
    updateWatchlists,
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
