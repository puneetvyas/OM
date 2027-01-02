import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { applyPanelBoundsEvent, applyPanelReattachEvent, type PersistedPrefs } from "../state/workspaceStore";
import { formatSignedPnl } from "../services/format";
import type { IpcClient, OpenPanelWindowOptions } from "../services/ipcClient";
import { EXIT_CODES, IPC_SCHEMA_VERSION, type IpcCommand } from "../types/ipc";

function makeNativeStubClient(
  onOpenPanelWindow: (
    panelId: string,
    title: string,
    linkGroup: string,
    exchange?: string,
    symbol?: string,
    opts?: OpenPanelWindowOptions,
  ) => Promise<string | null>,
  onClosePanelWindow: (slotId: string, layoutId?: string) => Promise<void> = async () => {},
): IpcClient {
  return {
    isPreview: false,
    async getEnv() {
      return { account_id: "TEST-ACC", is_demo: false, socket_path: "/tmp/test.sock", config_error: null };
    },
    openPanelWindow: onOpenPanelWindow,
    closePanelWindow: onClosePanelWindow,
    async registerHaltShortcut() {
      return { ok: true };
    },
    async call<T>(cmd: IpcCommand) {
      if (cmd.op === "ping") {
        return { schema_version: IPC_SCHEMA_VERSION, id: "p", ok: true, exit_code: EXIT_CODES.OK, data: { feed_health: "Healthy" } as T };
      }
      if (cmd.op === "risk_status") {
        return { schema_version: IPC_SCHEMA_VERSION, id: "r", ok: true, exit_code: EXIT_CODES.OK, data: { is_halted: false, is_locked: false } as T };
      }
      if (cmd.op === "session_status") {
        return { schema_version: IPC_SCHEMA_VERSION, id: "s", ok: true, exit_code: EXIT_CODES.OK, data: { session: { state: "SignedIn" } } as T };
      }
      return { schema_version: IPC_SCHEMA_VERSION, id: "ok", ok: true, exit_code: EXIT_CODES.OK, data: {} as T };
    },
  };
}

describe("workspace UI (WSP-1..6, ACC-6)", () => {
  beforeEach(() => {
    localStorage.clear();
    window.history.pushState({}, "", "/");
  });

  afterEach(() => {
    window.history.pushState({}, "", "/");
  });

  it("shows PAPER MODE banner, preview strip, theme switcher, and built-in layouts", async () => {
    render(<App />);
    expect(screen.getAllByText(/PAPER MODE/i).length).toBeGreaterThan(0);
    expect(screen.getByText(/BROWSER PREVIEW \(NO DAEMON\)/i)).toBeInTheDocument();

    const layoutSel = screen.getByLabelText("Workspace layout") as HTMLSelectElement;
    expect(layoutSel.value).toBe("intraday");
    fireEvent.change(layoutSel, { target: { value: "options" } });
    expect(layoutSel.value).toBe("options");

    const themeSel = screen.getByLabelText("Theme") as HTMLSelectElement;
    fireEvent.change(themeSel, { target: { value: "high-contrast" } });
    expect(document.documentElement.getAttribute("data-theme")).toBe("high-contrast");
  });

  it("formats signed P&L with sign and arrow (never colour alone, WSP-6)", () => {
    expect(formatSignedPnl("1250.5")).toEqual({ text: "+₹1,250.50 ▲", tone: "pos" });
    expect(formatSignedPnl("-420.1")).toEqual({ text: "−₹420.10 ▼", tone: "neg" });
    expect(formatSignedPnl("0.00")).toEqual({ text: "₹0.00", tone: "flat" });
  });

  it("opens command palette and pre-fills ticket without sending", async () => {
    render(<App />);
    fireEvent.click(screen.getByText(/Palette/i));
    const input = screen.getByLabelText("Command input");
    fireEvent.change(input, { target: { value: "BUY NSE:TCS 5 LIMIT 3900.00" } });
    expect(screen.getByText(/does NOT send/i)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect((screen.getByLabelText("Order symbol") as HTMLInputElement).value).toBe("TCS");
    expect((screen.getByLabelText("Order price") as HTMLInputElement).value).toBe("3900.00");
  });

  it("hides detached panel, saves custom layout via inline form, restores on restart and switch, and closes on re-attach", async () => {
    const openSpy = vi.fn(async () => "panel-slot-p-depth");
    const closeSpy = vi.fn(async () => {});
    const client = makeNativeStubClient(openSpy, closeSpy);
    const view1 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Pop out 5-Level Depth" })).toBeInTheDocument());

    fireEvent.click(screen.getByRole("button", { name: "Pop out 5-Level Depth" }));
    expect(openSpy).toHaveBeenCalledWith(
      "depth",
      "OM — 5-Level Depth",
      "A",
      "NSE",
      "INFY",
      expect.objectContaining({ slotId: "p-depth", width: 760, height: 580 }),
    );
    expect(screen.queryByRole("region", { name: "5-Level Depth" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Re-attach 5-Level Depth" })).toBeInTheDocument();

    // Save custom layout via inline TopBar form (no window.prompt!)
    fireEvent.click(screen.getByRole("button", { name: "Save Layout" }));
    fireEvent.change(screen.getByLabelText("New layout name"), { target: { value: "DualMonitor" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    const layoutSel = screen.getByLabelText("Workspace layout") as HTMLSelectElement;
    const savedId = layoutSel.value;
    expect(savedId.startsWith("custom-")).toBe(true);

    // Simulate app restart -> active custom layout reopens detached window on startup!
    view1.unmount();
    openSpy.mockClear();
    render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(openSpy).toHaveBeenCalledWith(
        "depth",
        "OM — 5-Level Depth",
        "A",
        "NSE",
        "INFY",
        expect.objectContaining({ slotId: "p-depth", width: 760, height: 580 }),
      ),
    );

    // Switching away closes old detached window (scoped by layoutId); switching back reopens it
    const layoutSel2 = screen.getByLabelText("Workspace layout") as HTMLSelectElement;
    closeSpy.mockClear();
    fireEvent.change(layoutSel2, { target: { value: "options" } });
    expect(closeSpy).toHaveBeenCalledWith("p-depth", savedId);
    openSpy.mockClear();
    fireEvent.change(layoutSel2, { target: { value: savedId } });
    expect(openSpy).toHaveBeenCalledWith(
      "depth",
      "OM — 5-Level Depth",
      "A",
      "NSE",
      "INFY",
      expect.objectContaining({ layoutId: savedId, slotId: "p-depth", width: 760, height: 580 }),
    );

    // Save a second custom layout sharing `p-depth` with a different link group & verify layout-scoped reconciliation (`X1-11`, `C4-2`)
    const custom1Id = savedId;
    fireEvent.click(screen.getByRole("button", { name: "Save Layout" }));
    fireEvent.change(screen.getByLabelText("New layout name"), { target: { value: "DualMonitor2" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    const custom2Id = layoutSel2.value;
    expect(custom2Id).not.toBe(custom1Id);
    expect(closeSpy).toHaveBeenCalledWith("p-depth", custom1Id);
    expect(openSpy).toHaveBeenCalledWith(
      "depth",
      "OM — 5-Level Depth",
      "A",
      "NSE",
      "INFY",
      expect.objectContaining({ layoutId: custom2Id, slotId: "p-depth" }),
    );

    // Re-attaching closes native window and docks panel back into grid (even in saved custom layout!)
    closeSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Re-attach 5-Level Depth" }));
    expect(closeSpy).toHaveBeenCalledWith("p-depth", custom2Id);
    expect(screen.getByRole("region", { name: "5-Level Depth" })).toBeInTheDocument();
  });

  it("delivers full SELL prefill to ticket popout from ticketless layout, non-ticket popout, and detached ticket", async () => {
    const openSpy = vi.fn(async () => "panel-order_ticket");
    const client = makeNativeStubClient(openSpy);

    // 1. Ticketless main layout (`investing`)
    const view1 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText("Workspace layout"), { target: { value: "investing" } });
    fireEvent.click(screen.getByText(/Palette/i));
    fireEvent.change(screen.getByLabelText("Command input"), { target: { value: "SELL NSE:TCS 5 LIMIT 3900.00" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(openSpy).toHaveBeenCalledWith("order_ticket", "OM — Order Ticket", "A", "NSE", "TCS", undefined);
    view1.unmount();

    // Mounting the popped-out ticket consumes full SELL prefill addressed to `panel-order_ticket`
    window.history.pushState({}, "", "/?popout=order_ticket&link=A&ex=NSE&sym=TCS");
    const view2 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm SELL/i })).toBeInTheDocument());
    expect((screen.getByLabelText("Order symbol") as HTMLInputElement).value).toBe("TCS");
    expect((screen.getByLabelText("Order quantity") as HTMLInputElement).value).toBe("5");
    expect((screen.getByLabelText("Order price") as HTMLInputElement).value).toBe("3900.00");
    view2.unmount();

    // 2. Detached ticket in main layout addresses `panel-l-intraday-s-p-ticket` instead of opening duplicate
    openSpy.mockClear();
    window.history.pushState({}, "", "/");
    const view3 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText("Workspace layout"), { target: { value: "intraday" } });
    await waitFor(() => expect(screen.getByRole("button", { name: "Pop out Order Ticket" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Pop out Order Ticket" }));
    openSpy.mockClear();
    fireEvent.click(screen.getByText(/Palette/i));
    fireEvent.change(screen.getByLabelText("Command input"), { target: { value: "SELL NSE:INFY 4 LIMIT 1510.00" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(openSpy).toHaveBeenCalledWith(
      "order_ticket",
      "OM — Order Ticket",
      "A",
      "NSE",
      "INFY",
      expect.objectContaining({ layoutId: "intraday", slotId: "p-ticket" }),
    );
    const slotPrefill = JSON.parse(
      localStorage.getItem("om-desktop-pending-prefill-v1:panel-l-intraday-s-p-ticket") || "{}",
    );
    expect(slotPrefill.side).toBe("Sell");
    expect(slotPrefill.quantity).toBe("4");
    expect(slotPrefill.price).toBe("1510.00");
    view3.unmount();

    // 3. Non-ticket popout (`depth`) ALSO resolves the active layout's detached ticket (`panel-l-intraday-s-p-ticket`)!
    openSpy.mockClear();
    window.history.pushState({}, "", "/?popout=depth&link=A&ex=NSE&sym=INFY");
    const view4 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByText(/Palette/i)).toBeInTheDocument());
    fireEvent.click(screen.getByText(/Palette/i));
    fireEvent.change(screen.getByLabelText("Command input"), { target: { value: "SELL NSE:TCS 3 LIMIT 3910.00" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(openSpy).toHaveBeenCalledWith(
      "order_ticket",
      "OM — Order Ticket",
      "A",
      "NSE",
      "TCS",
      expect.objectContaining({ layoutId: "intraday", slotId: "p-ticket" }),
    );
    const savedPrefill = JSON.parse(
      localStorage.getItem("om-desktop-pending-prefill-v1:panel-l-intraday-s-p-ticket") || "{}",
    );
    expect(savedPrefill.side).toBe("Sell");
    expect(savedPrefill.quantity).toBe("3");
    expect(savedPrefill.price).toBe("3910.00");
    view4.unmount();

    // Mounting the addressed detached ticket consumes & acknowledges the draft (`X1-14`)
    window.history.pushState({}, "", "/?popout=order_ticket&layout=intraday&slot=p-ticket&link=A&ex=NSE&sym=TCS");
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm SELL/i })).toBeInTheDocument());
    expect((screen.getByLabelText("Order symbol") as HTMLInputElement).value).toBe("TCS");
    expect((screen.getByLabelText("Order quantity") as HTMLInputElement).value).toBe("3");
    expect((screen.getByLabelText("Order price") as HTMLInputElement).value).toBe("3910.00");
    await waitFor(() =>
      expect(localStorage.getItem("om-desktop-pending-prefill-v1:panel-l-intraday-s-p-ticket")).toBeNull(),
    );
  });

  it("ignores delayed Destroyed/reattach event for an inactive layout after switching away (X1-11)", () => {
    const prefs: PersistedPrefs = {
      theme: "dark",
      activeLayoutId: "options",
      customLayouts: [],
      watchlists: [],
      activeWatchlistId: "wl-core",
      shortcuts: {
        halt: "CmdOrCtrl+Shift+H",
        command_palette: "CmdOrCtrl+K",
        buy: "CmdOrCtrl+B",
        sell: "CmdOrCtrl+S",
        flatten: "CmdOrCtrl+Shift+F",
        cancel_all: "CmdOrCtrl+Shift+C",
        lock: "CmdOrCtrl+Shift+L",
      },
      detachedByLayout: {
        intraday: { "p-depth": { x: 100, y: 80, width: 760, height: 580, panelType: "depth", linkGroup: "A" } },
      },
    };
    // Delayed Destroyed event from `intraday` while `options` is active must be ignored
    expect(applyPanelReattachEvent(prefs, { layoutId: "intraday", slotId: "p-depth" })).toBeNull();
    // Event targeting the active layout removes the detached entry as expected
    const activePrefs = { ...prefs, activeLayoutId: "intraday" };
    const updated = applyPanelReattachEvent(activePrefs, { layoutId: "intraday", slotId: "p-depth" });
    expect(updated?.detachedByLayout.intraday["p-depth"]).toBeUndefined();
  });

  it("routes palette SELL prefill to a converted-and-detached ticket slot from another window (X1-14)", async () => {
    const openSpy = vi.fn(async () => "panel-l-intraday-s-p-depth");
    const client = makeNativeStubClient(openSpy);

    const view1 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Panel type for p-depth")).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText("Panel type for p-depth"), { target: { value: "order_ticket" } });
    // Now p-depth is an Order Ticket; pop it out
    const popBtns = screen.getAllByRole("button", { name: "Pop out Order Ticket" });
    fireEvent.click(popBtns[0]);
    // Simulate a native window move/resize event — `panelType` and `linkGroup` MUST survive (`X1-14`)!
    const rawPrefs = JSON.parse(localStorage.getItem("om-desktop-state-v1") || "{}") as PersistedPrefs;
    const afterBounds = applyPanelBoundsEvent(rawPrefs, {
      layoutId: "intraday",
      slotId: "p-depth",
      x: 240,
      y: 120,
      width: 820,
      height: 610,
    });
    expect(afterBounds).not.toBeNull();
    expect(afterBounds!.detachedByLayout.intraday["p-depth"].panelType).toBe("order_ticket");
    expect(afterBounds!.detachedByLayout.intraday["p-depth"].linkGroup).toBe("A");
    localStorage.setItem("om-desktop-state-v1", JSON.stringify(afterBounds));
    view1.unmount();

    // From a non-ticket popout window (`watchlist`), palette SELL must target `panel-l-intraday-s-p-depth` with updated bounds
    openSpy.mockClear();
    window.history.pushState({}, "", "/?popout=watchlist&link=A");
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByText(/Palette/i)).toBeInTheDocument());
    fireEvent.click(screen.getByText(/Palette/i));
    fireEvent.change(screen.getByLabelText("Command input"), { target: { value: "SELL NSE:TCS 2 LIMIT 3920.00" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    expect(openSpy).toHaveBeenCalledWith(
      "order_ticket",
      "OM — Order Ticket",
      "A",
      "NSE",
      "TCS",
      expect.objectContaining({ layoutId: "intraday", slotId: "p-depth", x: 240, y: 120, width: 820, height: 610 }),
    );
    const saved = JSON.parse(
      localStorage.getItem("om-desktop-pending-prefill-v1:panel-l-intraday-s-p-depth") || "{}",
    );
    expect(saved.side).toBe("Sell");
    expect(saved.quantity).toBe("2");
    expect(saved.price).toBe("3920.00");
  });
});
