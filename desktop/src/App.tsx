import { useEffect } from "react";
import { CommandPalette } from "./components/CommandPalette";
import { EmergencyModals } from "./components/EmergencyModals";
import { TopBar } from "./components/TopBar";
import { WorkspaceGrid, renderPanelContent } from "./components/WorkspaceGrid";
import type { IpcClient } from "./services/ipcClient";
import { eventToAccelerator, normalizeAccelerator } from "./services/shortcuts";
import { useWorkspace, WorkspaceProvider } from "./state/workspaceStore";
import { PANEL_TITLES, type LinkGroup, type PanelType } from "./types/workspace";

function TerminalShell({ isPopout, popoutPanel, popoutLink }: { isPopout: boolean; popoutPanel: PanelType | null; popoutLink: LinkGroup }) {
  const ws = useWorkspace();

  // Wire ALL 7 configured shortcut actions (`C1-10`, `X1-14`) — zero silent dead bindings!
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const accel = normalizeAccelerator(eventToAccelerator(event));
      if (!accel) return;
      if (accel === normalizeAccelerator(ws.shortcuts.halt)) {
        event.preventDefault();
        void ws.triggerImmediateHalt("Keyboard Halt shortcut");
      } else if (accel === normalizeAccelerator(ws.shortcuts.command_palette)) {
        event.preventDefault();
        ws.setPaletteOpen(!ws.paletteOpen);
      } else if (accel === normalizeAccelerator(ws.shortcuts.flatten)) {
        event.preventDefault();
        ws.setEmergencyModal({ kind: "flatten" });
      } else if (accel === normalizeAccelerator(ws.shortcuts.cancel_all)) {
        event.preventDefault();
        ws.setEmergencyModal({ kind: "cancel_all" });
      } else if (accel === normalizeAccelerator(ws.shortcuts.lock)) {
        event.preventDefault();
        if (!ws.envReady) return;
        void ws.client
          .call({ op: "risk_lock", account_id: ws.env.account_id, mode: ws.mode, note: "Keyboard lock" })
          .then(() => ws.refreshHeaderStatus());
      } else if (accel === normalizeAccelerator(ws.shortcuts.buy) || accel === normalizeAccelerator(ws.shortcuts.sell)) {
        event.preventDefault();
        const side = accel === normalizeAccelerator(ws.shortcuts.buy) ? "Buy" : "Sell";
        const sym = ws.linkSymbols.A;
        ws.openOrFocusTicket({
          exchange: sym.exchange,
          tradingsymbol: sym.tradingsymbol,
          side,
          quantity: "1",
          orderType: "Limit",
          price: "",
          triggerPrice: "",
          product: sym.exchange === "NSE" || sym.exchange === "BSE" ? "CNC" : "NRML",
          validity: "Day",
          nonce: Date.now(),
        });
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [ws]);

  return (
    <div className="app-shell">
      <TopBar popoutLabel={isPopout && popoutPanel ? PANEL_TITLES[popoutPanel] : undefined} />
      {isPopout && popoutPanel ? (
        <main className="panel" style={{ flex: 1, margin: 6, resize: "none" }}>
          <div className="panel-body">{renderPanelContent(popoutPanel, popoutLink)}</div>
        </main>
      ) : (
        <WorkspaceGrid />
      )}
      <CommandPalette />
      <EmergencyModals />
    </div>
  );
}

export function App({ clientOverride }: { clientOverride?: IpcClient }) {
  const params = new URLSearchParams(window.location.search);
  const popoutParam = params.get("popout") as PanelType | null;
  const linkParam = (params.get("link") as LinkGroup | null) || "A";
  const isPopout = popoutParam !== null && popoutParam in PANEL_TITLES;

  return (
    <WorkspaceProvider clientOverride={clientOverride} isPopoutWindow={isPopout} popoutPanel={isPopout ? popoutParam : null}>
      <TerminalShell isPopout={isPopout} popoutPanel={isPopout ? popoutParam : null} popoutLink={linkParam} />
    </WorkspaceProvider>
  );
}
export default App;
