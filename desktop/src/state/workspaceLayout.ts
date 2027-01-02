import { useCallback, useMemo, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { emit } from "@tauri-apps/api/event";
import { isTauriRuntime, type IpcClient } from "../services/ipcClient";
import type { TradingMode } from "../types/ipc";
import {
  BUILTIN_LAYOUTS,
  PANEL_TITLES,
  type LayoutPreset,
  type LinkGroup,
  type PanelSlot,
  type PanelType,
  type ShortcutAction,
  type SymbolRef,
  type ThemeMode,
  type TicketDraftPrefill,
  type WindowBounds,
} from "../types/workspace";
import {
  applyPanelBoundsEvent,
  computePopoutWindowLabel,
  loadPrefs,
  patchPersistedPrefs,
  prefillStorageKey,
  readPendingPrefill,
  sanitizeSlotId,
  type PersistedPrefs,
} from "./workspacePrefs";

/** Preferences, layouts, watchlists, shortcuts, and detached panels. No effects. */
export function useWorkspaceLayout(args: {
  client: IpcClient;
  isPopoutWindow: boolean;
  popoutPanel: PanelType | null;
  mode: TradingMode;
  setGlobalHaltWarning: Dispatch<SetStateAction<string | null>>;
}) {
  const { client, isPopoutWindow, popoutPanel, mode, setGlobalHaltWarning } = args;
  const [prefs, setPrefs] = useState<PersistedPrefs>(loadPrefs);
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
  const myWindowLabel = useMemo(
    () => (isPopoutWindow && popoutPanel === "order_ticket" ? computePopoutWindowLabel(popoutPanel) : null),
    [isPopoutWindow, popoutPanel],
  );
  // Popout ticket windows read addressed draft WITHOUT erasing it until acknowledged (`X1-14`).
  const [ticketPrefill, setTicketPrefill] = useState<TicketDraftPrefill | null>(() =>
    myWindowLabel ? readPendingPrefill(myWindowLabel) : null,
  );
  const boundsTimersRef = useRef<Map<string, number>>(new Map());
  const startupReconciledRef = useRef(false);
  const [panelOverrides, setPanelOverrides] = useState<
    Record<string, { type?: PanelType; linkGroup?: LinkGroup }>
  >({});
  const [paletteOpen, setPaletteOpen] = useState(false);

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

  const setTheme = (theme: ThemeMode) => setPrefs(patchPersistedPrefs({ theme }));

  const selectLayout = (id: string) => {
    setPanelOverrides({});
    const latest = loadPrefs();
    const prevId = latest.activeLayoutId;
    const target = [...BUILTIN_LAYOUTS, ...latest.customLayouts].find((l) => l.id === id) ?? BUILTIN_LAYOUTS[0];
    setPrefs(patchPersistedPrefs({ activeLayoutId: id }));
    reconcileDetachedWindows(prevId, target, latest.detachedByLayout);
  };

  const saveCustomLayout = (name: string) => {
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
  };

  const deleteCustomLayout = (id: string) => {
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
  };

  const updatePanelType = (panelId: string, type: PanelType) =>
    setPanelOverrides((prev) => ({ ...prev, [panelId]: { ...prev[panelId], type } }));

  const updatePanelLink = (panelId: string, linkGroup: LinkGroup) =>
    setPanelOverrides((prev) => ({ ...prev, [panelId]: { ...prev[panelId], linkGroup } }));

  const setActiveWatchlistId = (id: string) => setPrefs(patchPersistedPrefs({ activeWatchlistId: id }));

  const updateWatchlists = (next: PersistedPrefs["watchlists"]) =>
    setPrefs(patchPersistedPrefs({ watchlists: next }));

  return {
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
  };
}
