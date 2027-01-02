import { act, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { IpcClient } from "../services/ipcClient";
import { WorkspaceProvider, useWorkspace } from "../state/workspaceStore";
import { EXIT_CODES, IPC_SCHEMA_VERSION } from "../types/ipc";

type Handler = (event: { payload: unknown }) => void;

const tauriEvents = vi.hoisted(() => {
  type Pending = { event: string; handler: Handler; resolve: (unlisten: () => void) => void };
  const pending: Pending[] = [];
  const live = new Map<string, Array<{ handler: Handler }>>();
  return {
    pending,
    live,
    listen(event: string, handler: Handler) {
      return new Promise<() => void>((resolve) => {
        pending.push({ event, handler, resolve });
      });
    },
    releaseAll() {
      const batch = pending.splice(0, pending.length);
      for (const item of batch) {
        const record = { handler: item.handler };
        const list = live.get(item.event) ?? [];
        list.push(record);
        live.set(item.event, list);
        item.resolve(() => {
          const current = live.get(item.event) ?? [];
          live.set(
            item.event,
            current.filter((entry) => entry !== record),
          );
        });
      }
    },
    pendingCount(event: string) {
      return pending.filter((item) => item.event === event).length;
    },
    liveHandlers(event: string): Handler[] {
      return (live.get(event) ?? []).map((entry) => entry.handler);
    },
    liveCount() {
      let count = 0;
      for (const list of live.values()) count += list.length;
      return count;
    },
    reset() {
      pending.length = 0;
      live.clear();
    },
  };
});

vi.mock("@tauri-apps/api/event", () => ({
  listen: tauriEvents.listen,
  emit: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async () => undefined),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ label: "main" }),
}));

const LATCH_KEY = "om-desktop-latch-v1:TEST-ACC";
const PREFS_KEY = "om-desktop-state-v1";

function client(): IpcClient {
  return {
    isPreview: false,
    async getEnv() {
      return { account_id: "TEST-ACC", is_demo: false, socket_path: "/tmp/om-test.sock", config_error: null };
    },
    async call<T>(cmd: Parameters<IpcClient["call"]>[0]) {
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
    async openPanelWindow() {
      return null;
    },
    async closePanelWindow() {},
    async registerHaltShortcut() {
      return { ok: true };
    },
  };
}

function LatchProbe() {
  const ws = useWorkspace();
  return <div data-testid="latch">{ws.activeUnknownLatch?.requestId ?? "none"}</div>;
}

async function mountAndRelease() {
  const view = render(
    <WorkspaceProvider clientOverride={client()}>
      <LatchProbe />
    </WorkspaceProvider>,
  );
  await waitFor(() => expect(tauriEvents.pendingCount("om://unknown-latch")).toBe(2));
  await act(async () => {
    tauriEvents.releaseAll();
    await Promise.resolve();
    await Promise.resolve();
  });
  return view;
}

describe("desktop event subscriptions", () => {
  beforeEach(() => {
    localStorage.clear();
    tauriEvents.reset();
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  });

  afterEach(() => {
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    tauriEvents.reset();
  });

  it("removes a listener that resolves after its effect has cleaned up", async () => {
    localStorage.setItem(
      LATCH_KEY,
      JSON.stringify({ requestId: "req-kept", summary: "BUY 1 NSE:INFY", latchedUtc: "2027-01-02T00:00:00Z", status: "unknown" }),
    );
    const view = await mountAndRelease();

    expect(tauriEvents.liveHandlers("om://unknown-latch")).toHaveLength(1);
    const handlers = tauriEvents.liveHandlers("om://unknown-latch");
    await act(async () => {
      for (const handler of [...handlers].reverse()) handler({ payload: null });
    });
    expect(screen.getByTestId("latch")).toHaveTextContent("req-kept");

    view.unmount();
    await act(async () => {
      await Promise.resolve();
    });
    expect(tauriEvents.liveCount()).toBe(0);
  });

  it("keeps every window position when two panels report bounds inside one debounce", async () => {
    localStorage.setItem(
      PREFS_KEY,
      JSON.stringify({
        activeLayoutId: "intraday",
        detachedByLayout: {
          intraday: {
            "p-depth": { x: 1, y: 1, width: 100, height: 100, panelType: "depth", linkGroup: "A" },
            "p-chart": { x: 2, y: 2, width: 110, height: 120, panelType: "chart", linkGroup: "A" },
          },
        },
      }),
    );
    const view = await mountAndRelease();
    const handler = tauriEvents.liveHandlers("om://panel-bounds").at(-1);
    expect(handler).toBeTypeOf("function");
    await act(async () => {
      handler?.({ payload: { layoutId: "intraday", slotId: "p-depth", x: 10, y: 20, width: 300, height: 400 } });
      handler?.({ payload: { layoutId: "intraday", slotId: "p-chart", x: 30, y: 40, width: 500, height: 600 } });
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 250));
    });

    const saved = JSON.parse(localStorage.getItem(PREFS_KEY) || "{}") as {
      detachedByLayout: { intraday: Record<string, { x: number }> };
    };
    expect(saved.detachedByLayout.intraday["p-depth"].x).toBe(10);
    expect(saved.detachedByLayout.intraday["p-chart"].x).toBe(30);
    view.unmount();
  });
});
