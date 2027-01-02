import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type { WindowRegistry } from "../state/desktopWindows";
import { registerLiveWindow, setWindowRegistryForTests, unregisterLiveWindow } from "../state/desktopWindows";
import type { IpcClient, OpenPanelWindowOptions, OrderLatchWire } from "../services/ipcClient";
import { EXIT_CODES, IPC_SCHEMA_VERSION, type IpcCommand, type IpcResponse } from "../types/ipc";

function makeDeferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function makeStubClient(overrides?: {
  onOrderPlace?: (cmd: IpcCommand) => unknown;
  onOrderList?: (cmd: IpcCommand) => unknown;
  onOrderCancel?: (cmd: IpcCommand) => unknown;
  onQuotesBatch?: (cmd: IpcCommand) => unknown;
  onFlatten?: (cmd: IpcCommand) => unknown;
  onUnlock?: (cmd: IpcCommand) => unknown;
  onRiskStatus?: (cmd: IpcCommand) => unknown;
  onCall?: (cmd: IpcCommand) => void;
  getOrderLatch?: IpcClient["getOrderLatch"];
  clearOrderLatch?: IpcClient["clearOrderLatch"];
  onOpenPanelWindow?: (
    panelId: string,
    title: string,
    linkGroup: string,
    exchange?: string,
    symbol?: string,
    opts?: OpenPanelWindowOptions,
  ) => Promise<string | null>;
  registerHaltResult?:
    | { ok: boolean; error?: string }
    | ((accelerator: string, mode: "Paper" | "Live") => { ok: boolean; error?: string });
  positionsResp?: unknown;
  haltResp?: unknown;
}): IpcClient {
  return {
    isPreview: false,
    async getEnv() {
      return { account_id: "TEST-ACC", is_demo: false, socket_path: "/tmp/test.sock", config_error: null };
    },
    async openPanelWindow(panelId, title, linkGroup, exchange, symbol, opts) {
      if (overrides?.onOpenPanelWindow) {
        return overrides.onOpenPanelWindow(panelId, title, linkGroup, exchange, symbol, opts);
      }
      return "panel-test-1";
    },
    async closePanelWindow() {
      return;
    },
    getOrderLatch: overrides?.getOrderLatch,
    clearOrderLatch: overrides?.clearOrderLatch,
    async registerHaltShortcut(accelerator, mode) {
      if (typeof overrides?.registerHaltResult === "function") {
        return overrides.registerHaltResult(accelerator, mode);
      }
      return overrides?.registerHaltResult ?? { ok: true };
    },
    async call<T>(cmd: IpcCommand) {
      overrides?.onCall?.(cmd);
      if (cmd.op === "order_place" && overrides?.onOrderPlace) {
        return overrides.onOrderPlace(cmd) as never;
      }
      if (cmd.op === "order_list" && overrides?.onOrderList) {
        return overrides.onOrderList(cmd) as never;
      }
      if (cmd.op === "order_cancel" && overrides?.onOrderCancel) {
        return overrides.onOrderCancel(cmd) as never;
      }
      if (cmd.op === "quotes_batch" && overrides?.onQuotesBatch) {
        return overrides.onQuotesBatch(cmd) as never;
      }
      if (cmd.op === "risk_flatten" && overrides?.onFlatten) {
        return overrides.onFlatten(cmd) as never;
      }
      if (cmd.op === "risk_unlock" && overrides?.onUnlock) {
        return overrides.onUnlock(cmd) as never;
      }
      if (cmd.op === "risk_halt") {
        return (
          overrides?.haltResp ?? {
            schema_version: IPC_SCHEMA_VERSION,
            id: "h1",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { halt_persisted: true, ledger_errors: [], order_outcomes: [] },
          }
        ) as never;
      }
      if (cmd.op === "ping") {
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ping1",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { feed_health: "Healthy" } as T,
        };
      }
      if (cmd.op === "risk_status") {
        if (overrides?.onRiskStatus) {
          return overrides.onRiskStatus(cmd) as never;
        }
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "r1",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { is_halted: false, is_locked: false } as T,
        };
      }
      if (cmd.op === "session_status") {
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "s1",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { session: { state: "SignedIn" } } as T,
        };
      }
      if (cmd.op === "positions") {
        return (
          overrides?.positionsResp ?? {
            schema_version: IPC_SCHEMA_VERSION,
            id: "p1",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { net: [], day: [], unsupported_count: 1 },
          }
        ) as never;
      }
      return {
        schema_version: IPC_SCHEMA_VERSION,
        id: "ok",
        ok: true,
        exit_code: EXIT_CODES.OK,
        data: {} as T,
      };
    },
  };
}

describe("trading safety & emergency controls (STP-1..6, CLI-6, EXIT-7, POS-1)", () => {
  beforeEach(() => {
    localStorage.clear();
    setWindowRegistryForTests(null);
    window.history.pushState({}, "", "/");
  });

  afterEach(() => {
    setWindowRegistryForTests(null);
    window.history.pushState({}, "", "/");
  });

  it("fires HALT immediately and warns prominently on partial cancel failure", async () => {
    const onCall = vi.fn();
    render(
      <App
        clientOverride={makeStubClient({
          onCall,
          haltResp: {
            schema_version: IPC_SCHEMA_VERSION,
            id: "h-warn",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              halt_persisted: false,
              ledger_errors: ["disk busy"],
              order_outcomes: [
                {
                  internal_id: "o1",
                  exchange: "NSE",
                  tradingsymbol: "INFY",
                  state_after: "Acknowledged",
                  action: { CancelFailed: { reason: "timeout" } },
                },
              ],
            },
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: "HALT" })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: "HALT" }));
    await waitFor(() => {
      expect(onCall).toHaveBeenCalledWith(expect.objectContaining({ op: "risk_halt" }));
      const dialog = screen.getByRole("dialog", { name: /HALT Triggered WITH WARNINGS/i });
      expect(within(dialog).getByText(/HALT WAS NOT PERSISTED/i)).toBeInTheDocument();
      expect(within(dialog).getByText(/1 cancel\(s\) failed: NSE:INFY/i)).toBeInTheDocument();
    });
  });

  it("surfaces persistent warning when global Halt shortcut registration fails", async () => {
    render(
      <App
        clientOverride={makeStubClient({
          registerHaltResult: { ok: false, error: "already bound by OS" },
        })}
      />,
    );
    await waitFor(() => {
      expect(screen.getByText(/Global Halt shortcut not armed/i)).toBeInTheDocument();
    });
  });

  it("enforces preview-first, invalidates on edit, and latches ticket on exit-7", async () => {
    const calls: IpcCommand[] = [];
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        calls.push(cmd);
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "u1",
          ok: false,
          exit_code: EXIT_CODES.UNKNOWN_ORDER,
          error: { code: "UNKNOWN_ORDER_STATE", message: "Reply timed out", exit_code: 7 },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());

    const confirmBtn = screen.getByRole("button", { name: /Confirm BUY/i });
    expect(confirmBtn).toBeDisabled(); // Cannot Confirm before Preview!

    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());

    // Editing any field invalidates preview immediately!
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1505.00" } });
    expect(confirmBtn).toBeDisabled();

    // Preview again, then Confirm -> exit 7 latches ticket!
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument();
      expect(confirmBtn).toBeDisabled();
      expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    });
    const confirmCallsBefore = calls.filter((c) => c.op === "order_place" && c.confirm).length;
    expect(confirmCallsBefore).toBe(1);
    fireEvent.click(confirmBtn);
    expect(calls.filter((c) => c.op === "order_place" && c.confirm).length).toBe(1);
  });

  it("warns about incomplete position coverage and never claims flat on failed read", async () => {
    render(<App clientOverride={makeStubClient()} />);
    await waitFor(() => expect(screen.getByRole("button", { name: "POSITIONS" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "POSITIONS" }));
    await waitFor(() => {
      expect(screen.getByText(/INCOMPLETE COVERAGE/i)).toBeInTheDocument();
    });
    expect(screen.queryByText(/Flat — no open positions/i)).not.toBeInTheDocument();
  });

  it("shows Positions unavailable (never Flat) when positions read fails", async () => {
    render(
      <App
        clientOverride={makeStubClient({
          positionsResp: {
            schema_version: IPC_SCHEMA_VERSION,
            id: "pf",
            ok: false,
            exit_code: EXIT_CODES.INFRA_ERROR,
            error: { code: "DAEMON_UNAVAILABLE", message: "socket closed", exit_code: 6 },
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: "POSITIONS" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "POSITIONS" }));
    await waitFor(() => {
      expect(screen.getByText(/Positions unavailable/i)).toBeInTheDocument();
    });
    expect(screen.queryByText(/Flat — no open positions/i)).not.toBeInTheDocument();
  });

  it("resets Flatten modal inputs when reopened and requires note for bounded limits", async () => {
    render(<App clientOverride={makeStubClient()} />);
    await waitFor(() => expect(screen.getByRole("button", { name: "FLATTEN" })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: "FLATTEN" }));
    fireEvent.change(screen.getByLabelText("Flatten bounded limits"), { target: { value: "NSE:INFY=1490.00" } });
    fireEvent.click(screen.getByRole("button", { name: /FLATTEN ALL POSITIONS/i }));
    await waitFor(() => {
      expect(screen.getByText(/audit note is required/i)).toBeInTheDocument();
    });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    fireEvent.click(screen.getByRole("button", { name: "FLATTEN" }));
    expect((screen.getByLabelText("Flatten bounded limits") as HTMLInputElement).value).toBe("");
  });

  it("invalidates preview on edit-and-revert and ignores stale in-flight preview replies", async () => {
    let previewCount = 0;
    const firstPreview = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          previewCount += 1;
          if (previewCount === 1) {
            return {
              schema_version: IPC_SCHEMA_VERSION,
              id: "prev-1",
              ok: true,
              exit_code: EXIT_CODES.OK,
              data: { preview: true, risk_verdict: "Allow" },
            };
          }
          return firstPreview.promise;
        }
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    const priceInput = screen.getByLabelText("Order price");
    const confirmBtn = screen.getByRole("button", { name: /Confirm BUY/i });

    // Edit and revert after completed preview keeps Confirm disabled
    fireEvent.change(priceInput, { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.change(priceInput, { target: { value: "1501.00" } });
    fireEvent.change(priceInput, { target: { value: "1500.00" } });
    expect(confirmBtn).toBeDisabled();

    // Edit and revert while preview is in flight ignores the stale response
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(previewCount).toBe(2));
    fireEvent.change(priceInput, { target: { value: "1502.00" } });
    fireEvent.change(priceInput, { target: { value: "1500.00" } });
    firstPreview.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "prev-2",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: true, risk_verdict: "Allow" },
    });
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    expect(confirmBtn).toBeDisabled();
  });

  it("persists exit-7 latch across remount and resets draft on explicit clear", async () => {
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "u-persist",
          ok: false,
          exit_code: EXIT_CODES.UNKNOWN_ORDER,
          error: { code: "UNKNOWN_ORDER_STATE", message: "socket dropped", exit_code: 7 },
        };
      },
    });
    const first = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order quantity"), { target: { value: "7" } });
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());

    first.unmount();
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled();

    fireEvent.click(screen.getByRole("button", { name: /Clear Latch/i }));
    await waitFor(() => expect(screen.queryByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).not.toBeInTheDocument());
    expect((screen.getByLabelText("Order price") as HTMLInputElement).value).toBe("");
    expect((screen.getByLabelText("Order quantity") as HTMLInputElement).value).toBe("1");
  });

  it("keeps partial Halt warning visible when a concurrent Unlock resolves", async () => {
    const unlockDeferred = makeDeferred<IpcResponse>();
    render(
      <App
        clientOverride={makeStubClient({
          onRiskStatus: () => ({
            schema_version: IPC_SCHEMA_VERSION,
            id: "rs-locked",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { is_halted: false, is_locked: true },
          }),
          onUnlock: () => unlockDeferred.promise,
          haltResp: {
            schema_version: IPC_SCHEMA_VERSION,
            id: "h-conc",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { halt_persisted: false, ledger_errors: ["io err"], order_outcomes: [] },
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: /Unlock/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Unlock/i }));
    fireEvent.change(screen.getByLabelText("Modal audit note"), { target: { value: "morning unlock" } });
    fireEvent.click(screen.getByRole("button", { name: /Authenticate & Unlock/i }));

    fireEvent.click(screen.getByRole("button", { name: "HALT" }));
    await waitFor(() =>
      expect(screen.getByRole("dialog", { name: /HALT Triggered WITH WARNINGS/i })).toBeInTheDocument(),
    );

    unlockDeferred.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ul-ok",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { is_locked: false },
    });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: /Confirm unlock/i })).not.toBeInTheDocument());
    expect(screen.getByRole("dialog", { name: /HALT Triggered WITH WARNINGS/i })).toBeInTheDocument();

    fireEvent.click(screen.getAllByRole("button", { name: "Acknowledge" })[0]);
    expect(screen.queryByRole("dialog", { name: /HALT Triggered WITH WARNINGS/i })).not.toBeInTheDocument();
  });

  it("keeps previous Halt shortcut active and unpersisted when OS rejects rebind", async () => {
    const client = makeStubClient({
      registerHaltResult: (accel) =>
        accel === "CmdOrCtrl+Shift+X" ? { ok: false, error: "busy" } : { ok: true },
    });
    const first = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText("Workspace layout"), { target: { value: "strategy" } });
    fireEvent.click(screen.getByRole("button", { name: /Shortcuts/i }));
    const input = screen.getByLabelText("Shortcut for halt") as HTMLInputElement;
    const originalBinding = input.value;
    fireEvent.change(input, { target: { value: "CmdOrCtrl+Shift+X" } });
    const row = input.closest("tr")!;
    fireEvent.click(within(row).getByRole("button", { name: "Save" }));
    await waitFor(() => {
      expect(screen.getByText(new RegExp(`keeping '${originalBinding.replace(/[+]/g, "\\+")}' active`, "i"))).toBeInTheDocument();
    });
    expect(screen.queryByText(/Saved halt = CmdOrCtrl\+Shift\+X/i)).not.toBeInTheDocument();

    first.unmount();
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: /Shortcuts/i }));
    expect((screen.getByLabelText("Shortcut for halt") as HTMLInputElement).value).toBe(originalBinding);
  });

  it("rotates request_id on definite refusal and warning retry, but keeps it on unchanged exit-6 retry", async () => {
    const confirmCalls: Array<{ request_id?: string | null; confirm_warnings?: boolean }> = [];
    let attempt = 0;
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op !== "order_place") return {};
        if (!cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        confirmCalls.push({ request_id: cmd.request_id, confirm_warnings: cmd.confirm_warnings });
        attempt += 1;
        if (attempt === 1) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "r-block",
            ok: false,
            exit_code: EXIT_CODES.BLOCKED,
            error: { code: "RISK_BLOCKED", message: "limit exceeded", exit_code: 4 },
          };
        }
        if (attempt === 2) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "r-warn",
            ok: false,
            exit_code: EXIT_CODES.BLOCKED,
            error: { code: "RISK_WARN_CONFIRM_REQUIRED", message: "confirm warning", exit_code: 4 },
          };
        }
        if (attempt === 3) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "r-infra",
            ok: false,
            exit_code: EXIT_CODES.INFRA_ERROR,
            error: { code: "DAEMON_UNAVAILABLE", message: "not connected", exit_code: 6 },
          };
        }
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "r-ok",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    const priceInput = screen.getByLabelText("Order price");
    const confirmBtn = screen.getByRole("button", { name: /Confirm BUY/i });

    // 1. Definite refusal -> rotates request_id
    fireEvent.change(priceInput, { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(confirmCalls).toHaveLength(1));

    // 2. Edit price + confirm -> new request_id -> RISK_WARN_CONFIRM_REQUIRED
    fireEvent.change(priceInput, { target: { value: "1495.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(confirmCalls).toHaveLength(2));
    expect(confirmCalls[1].request_id).not.toBe(confirmCalls[0].request_id);

    // 3. Tick Confirm warnings -> new request_id with confirm_warnings: true -> exit 6 infra error
    fireEvent.click(screen.getByLabelText(/Confirm warnings/i));
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(confirmCalls).toHaveLength(3));
    expect(confirmCalls[2].request_id).not.toBe(confirmCalls[1].request_id);
    expect(confirmCalls[2].confirm_warnings).toBe(true);

    // 4. Retry unchanged after exit 6 -> SAME request_id
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(confirmCalls).toHaveLength(4));
    expect(confirmCalls[3].request_id).toBe(confirmCalls[2].request_id);
  });

  it("drops old Fresh watchlist quote when symbol is reported missing and ignores stale polls", async () => {
    let pollIdx = 0;
    const stalePoll = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      onQuotesBatch: () => {
        pollIdx += 1;
        if (pollIdx === 1) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "qb-1",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              quotes: [
                {
                  exchange: "NSE",
                  tradingsymbol: "INFY",
                  instrument_token: 408065,
                  last_price: "1524.50",
                  close: "1512.00",
                  freshness: "Fresh",
                  received_utc: new Date().toISOString(),
                },
              ],
              missing: ["NSE:TCS", "NSE:RELIANCE"],
            },
          };
        }
        if (pollIdx === 2) return stalePoll.promise;
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "qb-3",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { quotes: [], missing: ["NSE:INFY", "NSE:TCS", "NSE:RELIANCE"] },
        };
      },
    });
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      render(<App clientOverride={client} />);
      await waitFor(() => expect(screen.getAllByText("Fresh").length).toBeGreaterThan(0));

      // Trigger poll #2 (slow, stale), then trigger a scope change (remove TCS) -> poll #3 runs immediately!
      await vi.advanceTimersByTimeAsync(2050);
      await waitFor(() => expect(pollIdx).toBe(2));
      fireEvent.click(screen.getByRole("button", { name: "Remove TCS" }));
      await waitFor(() => expect(pollIdx).toBeGreaterThanOrEqual(3));
      await waitFor(() => {
        const infyRow = screen.getByRole("button", { name: "Remove INFY" }).closest("tr")!;
        expect(within(infyRow).getByText("No Tick")).toBeInTheDocument();
        expect(within(infyRow).queryByText("Fresh")).not.toBeInTheDocument();
      });

      // Resolving stale poll #2 must NOT resurrect Fresh
      stalePoll.resolve({
        schema_version: IPC_SCHEMA_VERSION,
        id: "qb-2",
        ok: true,
        exit_code: EXIT_CODES.OK,
        data: {
          quotes: [
            {
              exchange: "NSE",
              tradingsymbol: "INFY",
              instrument_token: 408065,
              last_price: "1599.00",
              close: "1512.00",
              freshness: "Fresh",
              received_utc: new Date().toISOString(),
            },
          ],
          missing: [],
        },
      });
      await Promise.resolve();
      const infyRow = screen.getByRole("button", { name: "Remove INFY" }).closest("tr")!;
      expect(within(infyRow).getByText("No Tick")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows prominent warning banner when Flatten ok:true reports errors or blocked/waiting legs", async () => {
    render(
      <App
        clientOverride={makeStubClient({
          onFlatten: () => ({
            schema_version: IPC_SCHEMA_VERSION,
            id: "fl-warn",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              flatten_error: "broker busy",
              blocked_or_warn_legs: [{ symbol: "NSE:INFY" }],
              still_waiting_legs: [{ symbol: "NSE:TCS" }, { symbol: "NSE:RELIANCE" }],
            },
          }),
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: "FLATTEN" })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: "FLATTEN" }));
    fireEvent.click(screen.getByRole("button", { name: /FLATTEN ALL POSITIONS/i }));
    await waitFor(() => {
      const dialog = screen.getByRole("dialog", { name: /Flatten Completed WITH WARNINGS/i });
      const warning = within(dialog).getByRole("alert");
      expect(within(warning).getByText(/broker busy/i)).toBeInTheDocument();
      expect(within(warning).getByText(/1 blocked\/warning leg/i)).toBeInTheDocument();
      expect(within(warning).getByText(/2 leg\(s\) still waiting/i)).toBeInTheDocument();
    });
  });

  it("does not clear Positions failure when a delayed Orders success arrives", async () => {
    const delayedOrders = makeDeferred<IpcResponse>();
    render(
      <App
        clientOverride={makeStubClient({
          onOrderList: () => delayedOrders.promise,
          positionsResp: {
            schema_version: IPC_SCHEMA_VERSION,
            id: "pf-err",
            ok: false,
            exit_code: EXIT_CODES.INFRA_ERROR,
            error: { code: "DAEMON_UNAVAILABLE", message: "timeout", exit_code: 6 },
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: "POSITIONS" })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "POSITIONS" }));
    await waitFor(() => expect(screen.getByText(/Positions unavailable/i)).toBeInTheDocument());

    delayedOrders.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ord-late",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { orders: [] },
    });
    await Promise.resolve();
    expect(screen.getByText(/Positions unavailable/i)).toBeInTheDocument();
    expect(screen.queryByText(/Flat — no open positions/i)).not.toBeInTheDocument();
  });

  it("classifies deferred Cancel All orders separately from broker-accepted cancels", async () => {
    render(
      <App
        clientOverride={makeStubClient({
          onOrderList: () => ({
            schema_version: IPC_SCHEMA_VERSION,
            id: "ol-ca",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              orders: [
                {
                  internal_id: "o-acc",
                  exchange: "NSE",
                  tradingsymbol: "INFY",
                  side: "Buy",
                  product: "CNC",
                  order_type: "Limit",
                  validity: "Day",
                  quantity: 1,
                  filled_quantity: 0,
                  price: "1500.00",
                  state: "Acknowledged",
                  updated_utc: new Date().toISOString(),
                },
                {
                  internal_id: "o-def",
                  exchange: "NSE",
                  tradingsymbol: "TCS",
                  side: "Sell",
                  product: "CNC",
                  order_type: "Limit",
                  validity: "Day",
                  quantity: 2,
                  filled_quantity: 0,
                  price: "3900.00",
                  state: "Acknowledged",
                  updated_utc: new Date().toISOString(),
                },
                {
                  internal_id: "o-wd",
                  exchange: "NSE",
                  tradingsymbol: "SBIN",
                  side: "Buy",
                  product: "CNC",
                  order_type: "Limit",
                  validity: "Day",
                  quantity: 3,
                  filled_quantity: 0,
                  price: "800.00",
                  state: "RiskCheck",
                  updated_utc: new Date().toISOString(),
                },
                {
                  internal_id: "o-unk",
                  exchange: "NSE",
                  tradingsymbol: "HDFCBANK",
                  side: "Buy",
                  product: "CNC",
                  order_type: "Limit",
                  validity: "Day",
                  quantity: 1,
                  filled_quantity: 0,
                  price: "1700.00",
                  state: "Acknowledged",
                  updated_utc: new Date().toISOString(),
                },
              ],
            },
          }),
          onOrderCancel: (cmd) => {
            if (cmd.op !== "order_cancel") return {};
            if (cmd.internal_id === "o-acc") {
              return {
                schema_version: IPC_SCHEMA_VERSION,
                id: "oc-1",
                ok: true,
                exit_code: EXIT_CODES.OK,
                data: { status: "cancel_submitted", broker_accepted: true },
              };
            }
            if (cmd.internal_id === "o-wd") {
              return {
                schema_version: IPC_SCHEMA_VERSION,
                id: "oc-wd",
                ok: true,
                exit_code: EXIT_CODES.OK,
                data: { status: "withdrawn" },
              };
            }
            if (cmd.internal_id === "o-unk") {
              return {
                schema_version: IPC_SCHEMA_VERSION,
                id: "oc-unk",
                ok: true,
                exit_code: EXIT_CODES.OK,
                data: { unexpected: true },
              };
            }
            return {
              schema_version: IPC_SCHEMA_VERSION,
              id: "oc-2",
              ok: true,
              exit_code: EXIT_CODES.OK,
              data: { status: "cancel_submitted", broker_accepted: false },
            };
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.keyDown(window, { key: "C", ctrlKey: true, shiftKey: true });
    await waitFor(() => expect(screen.getByRole("dialog", { name: /Confirm cancel_all/i })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: /Confirm Cancel All/i }));
    await waitFor(() => {
      const dialog = screen.getByRole("dialog", { name: /Cancel All Requires Attention/i });
      expect(within(dialog).getByText(/NSE:TCS:deferred/i)).toBeInTheDocument();
      expect(within(dialog).getByText(/NSE:HDFCBANK:unknown/i)).toBeInTheDocument();
      expect(within(dialog).getByText(/"status": "withdrawn"/i)).toBeInTheDocument();
      expect(within(dialog).getByText(/"status": "broker_accepted"/i)).toBeInTheDocument();
    });
  });

  it("locks ticket and reserves request_id before Confirm dispatch, surviving edits and restart", async () => {
    const confirmDeferred = makeDeferred<IpcResponse>();
    const confirmCalls: IpcCommand[] = [];
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev-inflight",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        confirmCalls.push(cmd);
        return confirmDeferred.promise;
      },
    });
    const view1 = render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());

    const priceInput = screen.getByLabelText("Order price") as HTMLInputElement;
    const confirmBtn = screen.getByRole("button", { name: /Confirm BUY/i });
    const previewBtn = screen.getByRole("button", { name: /Preview \(Dry-Run\)/i });

    fireEvent.change(priceInput, { target: { value: "1500.00" } });
    fireEvent.click(previewBtn);
    await waitFor(() => expect(confirmBtn).not.toBeDisabled());

    fireEvent.click(confirmBtn);
    await waitFor(() => expect(confirmCalls).toHaveLength(1));

    // Durable reservation exists immediately under per-account latch key BEFORE reply arrives
    const rawLatch = localStorage.getItem("om-desktop-latch-v1:TEST-ACC");
    expect(rawLatch).not.toBeNull();
    expect(JSON.parse(rawLatch!).status).toBe("in_flight");

    // Inputs, Preview, and Confirm are locked while Confirm is in flight
    expect(priceInput).toBeDisabled();
    expect(previewBtn).toBeDisabled();
    expect(confirmBtn).toBeDisabled();
    expect(screen.getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument();

    // Simulate crash/restart before reply arrives -> reservation STILL blocks fresh submission!
    // Another window sees a live in-flight reservation and CANNOT clear it while recent.
    view1.unmount();
    render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(screen.getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument(),
    );
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled();
    expect(screen.queryByRole("button", { name: /Clear Latch/i })).not.toBeInTheDocument();
    expect(confirmCalls).toHaveLength(1);

    confirmDeferred.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-late",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    });
  });

  it("refuses to send order when durable reservation write fails", async () => {
    const confirmCalls: IpcCommand[] = [];
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev-fail-closed",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        confirmCalls.push(cmd);
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());

    const origSetItem = localStorage.setItem.bind(localStorage);
    const spy = vi.spyOn(localStorage, "setItem").mockImplementation((k, v) => {
      if (k.startsWith("om-desktop-latch-v1:")) throw new Error("quota exceeded");
      return origSetItem(k, v);
    });
    try {
      fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
      await waitFor(() => expect(screen.getByText(/order NOT sent/i)).toBeInTheDocument());
      expect(confirmCalls).toHaveLength(0);
    } finally {
      spy.mockRestore();
    }
  });

  it("never drops slow watchlist polls and marks quotes stale after 10s without fresh reply", async () => {
    let calls = 0;
    const secondPoll = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      onQuotesBatch: () => {
        calls += 1;
        if (calls === 1) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "qb-fast",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              quotes: [
                {
                  exchange: "NSE",
                  tradingsymbol: "INFY",
                  instrument_token: 408065,
                  last_price: "1524.50",
                  close: "1512.00",
                  freshness: "Fresh",
                  received_utc: new Date().toISOString(),
                },
              ],
              missing: ["NSE:TCS", "NSE:RELIANCE"],
            },
          };
        }
        return secondPoll.promise;
      },
    });
    vi.useFakeTimers({
      shouldAdvanceTime: true,
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
    try {
      render(<App clientOverride={client} />);
      await waitFor(() => expect(screen.getAllByText("Fresh").length).toBeGreaterThan(0));

      // Second poll starts after 2s and hangs for >10s: NO overlapping 3rd poll starts!
      await vi.advanceTimersByTimeAsync(2100);
      await waitFor(() => expect(calls).toBe(2));
      await vi.advanceTimersByTimeAsync(9000);
      expect(calls).toBe(2);

      // Aged-stale banner & badge appear even while poll #2 is still in flight
      await waitFor(() => expect(screen.getByText(/Stale \(10s\+\)/i)).toBeInTheDocument());

      // When slow poll #2 finally settles with an error, it is NOT discarded — error is surfaced!
      secondPoll.resolve({
        schema_version: IPC_SCHEMA_VERSION,
        id: "qb-timeout",
        ok: false,
        exit_code: EXIT_CODES.INFRA_ERROR,
        error: { code: "TIMEOUT", message: "daemon slow", exit_code: 6 },
      });
      await waitFor(() => expect(screen.getByText(/daemon slow/i)).toBeInTheDocument());
    } finally {
      vi.useRealTimers();
    }
  });

  it("tracks watchlist quote staleness per chunk so a slow second chunk cannot refresh an earlier chunk", async () => {
    const items = Array.from({ length: 201 }, (_, i) => ({
      exchange: "NSE" as const,
      tradingsymbol: `SYM${String(i).padStart(3, "0")}`,
      note: "",
      group: "Test",
    }));
    localStorage.setItem(
      "om-desktop-state-v1",
      JSON.stringify({
        theme: "dark",
        activeLayoutId: "intraday",
        customLayouts: [],
        watchlists: [{ id: "wl-big", name: "Big", items, showColumns: ["ltp", "chg", "vol", "note", "fresh"], sortBy: "symbol" }],
        activeWatchlistId: "wl-big",
        shortcuts: {},
        detachedByLayout: {},
      }),
    );
    let chunkCall = 0;
    const slowChunk2 = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      onQuotesBatch: (cmd) => {
        chunkCall += 1;
        if (chunkCall === 1 && cmd.op === "quotes_batch") {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "c1",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: {
              quotes: [
                {
                  exchange: "NSE",
                  tradingsymbol: "SYM000",
                  instrument_token: 1000,
                  last_price: "100.00",
                  close: "99.00",
                  freshness: "Fresh",
                  received_utc: new Date().toISOString(),
                },
              ],
              missing: [],
            },
          };
        }
        return slowChunk2.promise;
      },
    });
    vi.useFakeTimers({
      shouldAdvanceTime: true,
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"],
    });
    try {
      render(<App clientOverride={client} />);
      await waitFor(() => expect(chunkCall).toBe(2));
      const row0 = screen.getByRole("button", { name: "Remove SYM000" }).closest("tr")!;
      expect(within(row0).getByText("Fresh")).toBeInTheDocument();

      // Advance 11s while chunk 2 is still hanging; resolve chunk 2 with SYM200 Fresh
      await vi.advanceTimersByTimeAsync(11_000);
      slowChunk2.resolve({
        schema_version: IPC_SCHEMA_VERSION,
        id: "c2",
        ok: true,
        exit_code: EXIT_CODES.OK,
        data: {
          quotes: [
            {
              exchange: "NSE",
              tradingsymbol: "SYM200",
              instrument_token: 1200,
              last_price: "200.00",
              close: "198.00",
              freshness: "Fresh",
              received_utc: new Date().toISOString(),
            },
          ],
          missing: [],
        },
      });
      await waitFor(() => {
        const row200 = screen.getByRole("button", { name: "Remove SYM200" }).closest("tr")!;
        expect(within(row200).getByText("Fresh")).toBeInTheDocument();
      });
      // Chunk 1's SYM000 MUST remain Stale (10s+), never refreshed by chunk 2's arrival!
      expect(within(row0).getByText("Stale (10s+)")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("unconditionally latches exit-7 even when another window overwrote or removed localStorage", async () => {
    const confirmDeferred = makeDeferred<IpcResponse>();
    let sentReqId = "";
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev-ow",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        if (cmd.op === "order_place") sentReqId = cmd.request_id || "";
        return confirmDeferred.promise;
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(sentReqId).not.toBe(""));

    // Simulate another window overwriting then deleting the latch while Confirm is in flight
    localStorage.setItem(
      "om-desktop-latch-v1:TEST-ACC",
      JSON.stringify({ requestId: "other-req", summary: "SELL 1 NSE:TCS", latchedUtc: new Date().toISOString(), status: "in_flight" }),
    );
    localStorage.removeItem("om-desktop-latch-v1:TEST-ACC");

    confirmDeferred.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "u-ow",
      ok: false,
      exit_code: EXIT_CODES.UNKNOWN_ORDER,
      error: { code: "UNKNOWN_ORDER_STATE", message: "reply lost", exit_code: 7 },
    });

    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());
    const stored = JSON.parse(localStorage.getItem("om-desktop-latch-v1:TEST-ACC") || "{}");
    expect(stored.requestId).toBe(sentReqId);
    expect(stored.status).toBe("unknown");
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled();
  });

  it("does not clear another order's latch when native gate returns ORDER_DISPATCH_IN_FLIGHT", async () => {
    let confirmCalls = 0;
    const client = makeStubClient({
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev-gate",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        confirmCalls += 1;
        // Simulate window A grabbing the latch right after window B clicked Confirm
        localStorage.setItem(
          "om-desktop-latch-v1:TEST-ACC",
          JSON.stringify({
            requestId: "req-window-A",
            summary: "BUY 1 NSE:INFY",
            latchedUtc: new Date().toISOString(),
            status: "in_flight",
          }),
        );
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "gate-block",
          ok: false,
          exit_code: EXIT_CODES.BLOCKED,
          error: { code: "ORDER_DISPATCH_IN_FLIGHT", message: "another order in flight", exit_code: 4 },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));

    await waitFor(() => expect(confirmCalls).toBe(1));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled());
    const stored = JSON.parse(localStorage.getItem("om-desktop-latch-v1:TEST-ACC") || "{}");
    expect(stored.requestId).toBe("req-window-A");
  });

  it("replaces rejected optimistic latch with authoritative native holder on ORDER_DISPATCH_IN_FLIGHT", async () => {
    let nativeOwner: { request_id: string; summary: string; status: string; latched_utc: string } | null = null;
    const client = makeStubClient({
      getOrderLatch: async () => nativeOwner,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) {
          return {
            schema_version: IPC_SCHEMA_VERSION,
            id: "prev-x6",
            ok: true,
            exit_code: EXIT_CODES.OK,
            data: { preview: true, risk_verdict: "Allow" },
          };
        }
        // Native gate acquired by another window right before this Confirm reached IPC
        nativeOwner = {
          request_id: "req-native-owner",
          summary: "SELL 5 NSE:TCS",
          status: "in_flight",
          latched_utc: new Date().toISOString(),
        };
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "x6-refused",
          ok: false,
          exit_code: EXIT_CODES.BLOCKED,
          error: { code: "ORDER_DISPATCH_IN_FLIGHT", message: "owned by req-native-owner", exit_code: 4 },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));

    await waitFor(() => expect(screen.getByText(/owned by req-native-owner/i)).toBeInTheDocument());
    await waitFor(() => {
      const stored = JSON.parse(localStorage.getItem("om-desktop-latch-v1:TEST-ACC") || "{}");
      expect(stored.requestId).toBe("req-native-owner");
      expect(stored.summary).toBe("SELL 5 NSE:TCS");
    });
  });

  it("keeps latch and shows error when native clearOrderLatch fails", async () => {
    localStorage.setItem(
      "om-desktop-latch-v1:TEST-ACC",
      JSON.stringify({
        requestId: "req-stuck",
        summary: "BUY 1 NSE:INFY",
        latchedUtc: new Date(Date.now() - 60_000).toISOString(),
        status: "unknown",
      }),
    );
    const client = makeStubClient({
      clearOrderLatch: async () => {
        throw new Error("disk read-only");
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Clear Latch/i })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: /Clear Latch/i }));

    await waitFor(() => expect(screen.getByText(/disk read-only/i)).toBeInTheDocument());
    expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument();
    expect(JSON.parse(localStorage.getItem("om-desktop-latch-v1:TEST-ACC") || "{}").requestId).toBe("req-stuck");
  });

  const LATCH_KEY = "om-desktop-latch-v1:TEST-ACC";

  function previewResponse(): IpcResponse {
    return {
      schema_version: IPC_SCHEMA_VERSION,
      id: "prev-native",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: true, risk_verdict: "Allow" },
    };
  }

  /** Native store that removes a definite reservation before the command reply, matching `finish_dispatch`. */
  function makeFinishingReservation(reply: (cmd: IpcCommand) => IpcResponse) {
    let record: OrderLatchWire | null = null;
    let live = false;
    const requestIds: string[] = [];
    const client = makeStubClient({
      getOrderLatch: async () => record,
      clearOrderLatch: async (_accountId, requestId) => {
        if (live) {
          throw new Error("cannot clear reservation while order dispatch is still actively in flight");
        }
        if (!record) return { outcome: "not_found" };
        if (record.request_id !== requestId) {
          return { outcome: "owned_by_other", request_id: record.request_id };
        }
        record = null;
        return { outcome: "cleared" };
      },
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        if (cmd.op !== "order_place") throw new Error(`unexpected ${cmd.op}`);
        requestIds.push(cmd.request_id || "");
        record = {
          request_id: cmd.request_id || "",
          summary: `${cmd.side} ${cmd.quantity} ${cmd.exchange}:${cmd.tradingsymbol}`,
          status: "in_flight",
          latched_utc: new Date().toISOString(),
        };
        live = true;
        const resp = reply(cmd);
        const ambiguous = !resp.ok && resp.exit_code === EXIT_CODES.UNKNOWN_ORDER;
        if (ambiguous && record) record = { ...record, status: "unknown" };
        else record = null;
        live = false;
        return resp;
      },
    });
    return { client, requestIds };
  }

  async function previewThenConfirm() {
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
  }

  it("clears the ticket after a successful confirm when native already removed the reservation", async () => {
    const native = makeFinishingReservation(() => ({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-done",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    }));
    render(<App clientOverride={native.client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(screen.queryByText(/DISPATCH IN PROGRESS/i)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(native.requestIds).toHaveLength(1));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(native.requestIds).toHaveLength(2));
    expect(native.requestIds[1]).not.toBe(native.requestIds[0]);
  });

  it("clears the ticket after a definite refusal when native already removed the reservation", async () => {
    const native = makeFinishingReservation(() => ({
      schema_version: IPC_SCHEMA_VERSION,
      id: "refused",
      ok: false,
      exit_code: EXIT_CODES.BROKER_REJECTED,
      error: { code: "BROKER_REJECTED", message: "margin", exit_code: EXIT_CODES.BROKER_REJECTED },
    }));
    render(<App clientOverride={native.client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/\[exit 4\] margin/i)).toBeInTheDocument());
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(native.requestIds).toHaveLength(2));
    expect(native.requestIds[1]).not.toBe(native.requestIds[0]);
  });

  it("clears the ticket after an infrastructure error when native already removed the reservation", async () => {
    const native = makeFinishingReservation(() => ({
      schema_version: IPC_SCHEMA_VERSION,
      id: "infra",
      ok: false,
      exit_code: EXIT_CODES.INFRA_ERROR,
      error: { code: "IPC_TASK_FAILED", message: "socket closed before send", exit_code: EXIT_CODES.INFRA_ERROR },
    }));
    render(<App clientOverride={native.client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/socket closed before send/i)).toBeInTheDocument());
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(native.requestIds).toHaveLength(2));
    expect(native.requestIds[1]).toBe(native.requestIds[0]);
  });

  it("drops a stale in-flight latch on startup when native has no reservation", async () => {
    localStorage.setItem(
      LATCH_KEY,
      JSON.stringify({
        requestId: "req-finished",
        summary: "BUY 1 NSE:INFY",
        latchedUtc: new Date().toISOString(),
        status: "in_flight",
        ownerWindowId: "dead-window",
      }),
    );
    render(<App clientOverride={makeStubClient({ getOrderLatch: async () => null })} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(screen.queryByText(/DISPATCH IN PROGRESS/i)).not.toBeInTheDocument();
  });

  it("keeps an unknown-outcome latch on startup when native has no reservation", async () => {
    localStorage.setItem(
      LATCH_KEY,
      JSON.stringify({
        requestId: "req-unknown",
        summary: "BUY 1 NSE:INFY",
        latchedUtc: new Date().toISOString(),
        status: "unknown",
        ownerWindowId: "dead-window",
      }),
    );
    render(<App clientOverride={makeStubClient({ getOrderLatch: async () => null })} />);
    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").requestId).toBe("req-unknown");
    expect(screen.getByRole("button", { name: /Clear Latch/i })).toBeInTheDocument();
  });

  it("keeps an in-flight latch when the native reservation store cannot be read", async () => {
    localStorage.setItem(
      LATCH_KEY,
      JSON.stringify({
        requestId: "req-unreadable",
        summary: "BUY 1 NSE:INFY",
        latchedUtc: new Date().toISOString(),
        status: "in_flight",
        ownerWindowId: "other-window",
      }),
    );
    render(
      <App
        clientOverride={makeStubClient({
          getOrderLatch: async () => {
            throw new Error("disk unreadable");
          },
        })}
      />,
    );
    await waitFor(() => expect(screen.getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").requestId).toBe("req-unreadable");
    expect(screen.queryByRole("button", { name: /Clear Latch/i })).not.toBeInTheDocument();
  });

  it("drops a stale in-flight latch when the window regains focus and native has no reservation", async () => {
    let record: OrderLatchWire | null = {
      request_id: "req-other",
      summary: "SELL 1 NSE:TCS",
      status: "in_flight",
      latched_utc: new Date().toISOString(),
    };
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      render(<App clientOverride={makeStubClient({ getOrderLatch: async () => record })} />);
      await waitFor(() => expect(screen.getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument());
      record = null;
      fireEvent.focus(window);
      await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
      expect(localStorage.getItem(LATCH_KEY)).toBeNull();
      expect(screen.queryByText(/DISPATCH IN PROGRESS/i)).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("drops a stale in-flight latch when the ticket closed during confirm and native already finished", async () => {
    const pending = makeDeferred<IpcResponse>();
    let record: OrderLatchWire | null = null;
    const client = makeStubClient({
      getOrderLatch: async () => record,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        if (cmd.op !== "order_place") throw new Error(`unexpected ${cmd.op}`);
        record = {
          request_id: cmd.request_id || "",
          summary: "BUY 1 NSE:INFY",
          status: "in_flight",
          latched_utc: new Date().toISOString(),
        };
        return pending.promise;
      },
    });
    const view = render(<App clientOverride={client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("in_flight");
    view.unmount();
    record = null;
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(screen.queryByText(/DISPATCH IN PROGRESS/i)).not.toBeInTheDocument();
  });

  it("offers latch recovery when another window's dispatch lease is released without remounting", async () => {
    const record: OrderLatchWire = {
      request_id: "req-owner",
      summary: "SELL 2 NSE:TCS",
      status: "in_flight",
      latched_utc: new Date().toISOString(),
    };
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      render(<App clientOverride={makeStubClient({ getOrderLatch: async () => ({ ...record }) })} />);
      await waitFor(() => expect(screen.getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument());
      expect(screen.queryByRole("button", { name: /Clear Latch/i })).not.toBeInTheDocument();
      record.status = "abandoned";
      await vi.advanceTimersByTimeAsync(1000);
      await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNRESOLVED DISPATCH/i)).toBeInTheDocument());
      expect(screen.getByRole("button", { name: /Clear Latch/i })).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a new in-flight reservation when a delayed empty native read returns after confirm starts", async () => {
    const firstRead = makeDeferred<OrderLatchWire | null>();
    const confirmGate = makeDeferred<IpcResponse>();
    let reads = 0;
    const client = makeStubClient({
      getOrderLatch: async () => {
        reads += 1;
        if (reads === 1) return firstRead.promise;
        return null;
      },
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return confirmGate.promise;
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(reads).toBe(1));
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    const reserved = localStorage.getItem(LATCH_KEY);
    expect(JSON.parse(reserved || "{}").status).toBe("in_flight");
    firstRead.resolve(null);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(localStorage.getItem(LATCH_KEY)).toBe(reserved);
    expect(screen.getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    confirmGate.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-late-read",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    });
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
  });

  it("keeps a pending reservation when another window refreshes before native acquisition", async () => {
    let native: OrderLatchWire | null = null;
    const confirmGate = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      getOrderLatch: async () => native,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return confirmGate.promise;
      },
    });
    const other = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(other.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    const sender = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    fireEvent.change(within(sender.container).getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled(),
    );
    fireEvent.click(within(sender.container).getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(within(sender.container).getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").nativeAck).toBe(false);
    fireEvent.focus(window);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("in_flight");
    expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    confirmGate.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-pending",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    });
    await waitFor(() => expect(within(sender.container).getByText(/Order submitted/i)).toBeInTheDocument());
  });

  it("keeps a pending reservation when a window opens before native acquisition", async () => {
    let native: OrderLatchWire | null = null;
    const confirmGate = makeDeferred<IpcResponse>();
    let reads = 0;
    const client = makeStubClient({
      getOrderLatch: async () => {
        reads += 1;
        return native;
      },
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return confirmGate.promise;
      },
    });
    const sender = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    fireEvent.change(within(sender.container).getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled(),
    );
    fireEvent.click(within(sender.container).getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(within(sender.container).getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    const readsBeforeOpen = reads;
    const opened = render(<App clientOverride={client} />);
    await waitFor(() => expect(reads).toBeGreaterThan(readsBeforeOpen));
    await waitFor(() =>
      expect(within(opened.container).getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument(),
    );
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("in_flight");
    expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    confirmGate.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-opened-during-gap",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    });
    await waitFor(() => expect(within(sender.container).getByText(/Order submitted/i)).toBeInTheDocument());
  });

  it("does not send an order until owner registration is acknowledged", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const ids = new Set<string>();
    const registry: WindowRegistry = {
      async register(windowId: string) {
        await gate;
        ids.add(windowId);
      },
      unregister(windowId: string) {
        ids.delete(windowId);
      },
      async alive(windowId: string) {
        return ids.has(windowId);
      },
    };
    setWindowRegistryForTests(registry);
    let confirms = 0;
    const confirmGate = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        return confirmGate.promise;
      },
    });
    const sender = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    fireEvent.change(within(sender.container).getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled(),
    );
    fireEvent.click(within(sender.container).getByRole("button", { name: /Confirm BUY/i }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(confirms).toBe(0);
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    release();
    await waitFor(() => expect(within(sender.container).getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    expect(confirms).toBe(1);
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("in_flight");
    const opened = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(opened.container).getByText(/DISPATCH IN PROGRESS IN ANOTHER WINDOW/i)).toBeInTheDocument(),
    );
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("in_flight");
    expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).toBeDisabled();
    confirmGate.resolve({
      schema_version: IPC_SCHEMA_VERSION,
      id: "ok-after-register",
      ok: true,
      exit_code: EXIT_CODES.OK,
      data: { preview: false },
    });
    await waitFor(() => expect(within(sender.container).getByText(/Order submitted/i)).toBeInTheDocument());
  });

  it("does not send an order when window registration fails", async () => {
    setWindowRegistryForTests({
      async register() {
        throw new Error("owner lock busy");
      },
      unregister() {},
      async alive() {
        return false;
      },
    });
    let confirms = 0;
    const client = makeStubClient({
      getOrderLatch: async () => null,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        throw new Error("confirm must not be sent");
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByText(/owner lock busy/i)).toBeInTheDocument());
    expect(screen.getByText(/order NOT sent/i)).toBeInTheDocument();
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(confirms).toBe(0);
  });

  it("drops an in-flight latch once its owner window is gone and native has no reservation", async () => {
    const confirmGate = makeDeferred<IpcResponse>();
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return confirmGate.promise;
      },
    });
    const observer = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(observer.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    const sender = render(<App clientOverride={client} />);
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled(),
    );
    fireEvent.change(within(sender.container).getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(within(sender.container).getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() =>
      expect(within(sender.container).getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled(),
    );
    fireEvent.click(within(sender.container).getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(within(sender.container).getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    sender.unmount();
    fireEvent.focus(window);
    await waitFor(() => expect(localStorage.getItem(LATCH_KEY)).toBeNull());
    expect(within(observer.container).queryByText(/DISPATCH IN PROGRESS/i)).not.toBeInTheDocument();
    expect(within(observer.container).getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled();
  });

  it("reports a submitted order when latch cleanup is rejected", async () => {
    const requestIds: string[] = [];
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => {
        throw new Error("latch disk full");
      },
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        if (cmd.op !== "order_place") throw new Error(cmd.op);
        requestIds.push(cmd.request_id || "");
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok-clear-fail",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false, broker_order_id: "kept-off-screen" },
        };
      },
    });
    render(<App clientOverride={client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
    expect(screen.getByText(/latch disk full/i)).toBeInTheDocument();
    expect(screen.queryByText(/kept-off-screen/i)).not.toBeInTheDocument();
    await waitFor(() => expect(localStorage.getItem(LATCH_KEY)).toBeNull());
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(requestIds).toHaveLength(2));
    expect(requestIds[1]).not.toBe(requestIds[0]);
  });

  it("shows a refusal when latch cleanup is rejected", async () => {
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => {
        throw new Error("latch disk full");
      },
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "refused-clear-fail",
          ok: false,
          exit_code: EXIT_CODES.BROKER_REJECTED,
          error: { code: "BROKER_REJECTED", message: "margin", exit_code: EXIT_CODES.BROKER_REJECTED },
        };
      },
    });
    render(<App clientOverride={client} />);
    await previewThenConfirm();
    await waitFor(() => {
      expect(screen.getByText(/\[exit 4\] margin/i)).toBeInTheDocument();
      expect(screen.getByText(/latch disk full/i)).toBeInTheDocument();
    });
    await waitFor(() => expect(localStorage.getItem(LATCH_KEY)).toBeNull());
    expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled();
  });

  it("keeps a thrown confirm latched through live and empty native reads until the operator clears it", async () => {
    const requestIds: string[] = [];
    let native: OrderLatchWire | null = null;
    let live = false;
    let reads = 0;
    const client = makeStubClient({
      getOrderLatch: async () => {
        reads += 1;
        return native;
      },
      clearOrderLatch: async () => {
        if (live) {
          throw new Error("cannot clear reservation while order dispatch is still actively in flight");
        }
        native = null;
        return { outcome: "not_found" };
      },
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        if (cmd.op !== "order_place") throw new Error(`unexpected ${cmd.op}`);
        requestIds.push(cmd.request_id || "");
        native = {
          request_id: cmd.request_id || "",
          summary: `${cmd.side} ${cmd.quantity} ${cmd.exchange}:${cmd.tradingsymbol}`,
          status: "in_flight",
          latched_utc: new Date().toISOString(),
        };
        live = true;
        throw new Error("confirm transport failed");
      },
    });
    const view = render(<App clientOverride={client} />);
    await previewThenConfirm();
    await waitFor(() => expect(screen.getByText(/CONFIRM IN FLIGHT/i)).toBeInTheDocument());
    await waitFor(() => expect(screen.queryByText(/CONFIRM IN FLIGHT/i)).not.toBeInTheDocument());
    expect(
      screen.getByText("UNKNOWN ORDER STATE: confirm transport failed — DO NOT resend. Check Orders."),
    ).toBeInTheDocument();
    const latched = JSON.parse(localStorage.getItem(LATCH_KEY) || "{}");
    expect(latched.status).toBe("unknown");
    expect(latched.requestId).toBe(requestIds[0]);
    const readsBeforeRefresh = reads;
    fireEvent.focus(window);
    await waitFor(() => expect(reads).toBeGreaterThan(readsBeforeRefresh));
    const afterLiveRead = JSON.parse(localStorage.getItem(LATCH_KEY) || "{}");
    expect(afterLiveRead.status).toBe("unknown");
    expect(afterLiveRead.nativeAck).not.toBe(true);
    expect(afterLiveRead.requestId).toBe(requestIds[0]);
    fireEvent.click(screen.getByRole("button", { name: /Clear Latch/i }));
    await waitFor(() =>
      expect(screen.getByText(/still actively in flight/i)).toBeInTheDocument(),
    );
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").requestId).toBe(requestIds[0]);
    view.unmount();
    native = null;
    live = false;
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").requestId).toBe(requestIds[0]);
    expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    expect(requestIds).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: /Clear Latch/i }));
    await waitFor(() => expect(localStorage.getItem(LATCH_KEY)).toBeNull());
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    await previewThenConfirm();
    await waitFor(() => expect(requestIds).toHaveLength(2));
    expect(requestIds[1]).not.toBe(requestIds[0]);
  });

  it("keeps an unknown latch when a rejected confirm reconciles a live reservation", async () => {
    const pending = makeDeferred<OrderLatchWire | null>();
    let reads = 0;
    let native: OrderLatchWire | null = null;
    const client = makeStubClient({
      getOrderLatch: async () => {
        reads += 1;
        if (reads === 1) return null;
        if (reads === 2) return pending.promise;
        return native;
      },
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        if (cmd.op !== "order_place") throw new Error(`unexpected ${cmd.op}`);
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "reconcile-unknown",
          ok: false,
          exit_code: EXIT_CODES.BLOCKED,
          error: {
            code: "ORDER_DISPATCH_IN_FLIGHT",
            message: "owned by the same request",
            exit_code: EXIT_CODES.BLOCKED,
          },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(reads).toBe(1));
    await previewThenConfirm();
    await waitFor(() => expect(reads).toBe(2));
    const acquired = JSON.parse(localStorage.getItem(LATCH_KEY) || "{}");
    expect(acquired.status).toBe("in_flight");
    localStorage.setItem(LATCH_KEY, JSON.stringify({ ...acquired, status: "unknown" }));
    pending.resolve({
      request_id: acquired.requestId,
      summary: acquired.summary,
      status: "in_flight",
      latched_utc: acquired.latchedUtc,
    });
    await waitFor(() => expect(screen.getByText(/owned by the same request/i)).toBeInTheDocument());
    await waitFor(() => expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument());
    const preserved = JSON.parse(localStorage.getItem(LATCH_KEY) || "{}");
    expect(preserved.status).toBe("unknown");
    expect(preserved.nativeAck).not.toBe(true);
    expect(preserved.requestId).toBe(acquired.requestId);
    native = null;
    fireEvent.focus(window);
    await waitFor(() => expect(reads).toBeGreaterThan(2));
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").status).toBe("unknown");
    expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled();
  });

  function hangingNativeRead() {
    let reads = 0;
    const slowRead = makeDeferred<OrderLatchWire | null>();
    const client = {
      getOrderLatch: async () => {
        reads += 1;
        if (reads === 1) return null;
        return slowRead.promise;
      },
      clearOrderLatch: async () => {
        throw new Error("latch disk full");
      },
    };
    return { reads: () => reads, slowRead, client };
  }

  it("shows a submitted order before the native read when latch cleanup fails", async () => {
    const native = hangingNativeRead();
    const client = makeStubClient({
      ...native.client,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok-before-read",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false, broker_order_id: "kept-off-screen" },
        };
      },
    });
    render(<App clientOverride={client} />);
    try {
      await waitFor(() => expect(native.reads()).toBe(1));
      await previewThenConfirm();
      await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
      expect(screen.getByText(/latch disk full/i)).toBeInTheDocument();
      expect(screen.queryByText(/risk_verdict/i)).not.toBeInTheDocument();
      expect(screen.queryByText(/kept-off-screen/i)).not.toBeInTheDocument();
    } finally {
      native.slowRead.resolve(null);
    }
  });

  it("shows a refusal before the native read when latch cleanup fails", async () => {
    const native = hangingNativeRead();
    const client = makeStubClient({
      ...native.client,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "refused-before-read",
          ok: false,
          exit_code: EXIT_CODES.BROKER_REJECTED,
          error: { code: "BROKER_REJECTED", message: "margin", exit_code: EXIT_CODES.BROKER_REJECTED },
        };
      },
    });
    render(<App clientOverride={client} />);
    try {
      await waitFor(() => expect(native.reads()).toBe(1));
      await previewThenConfirm();
      await waitFor(() => expect(screen.getByText(/\[exit 4\] margin/i)).toBeInTheDocument());
      expect(screen.getByText(/latch disk full/i)).toBeInTheDocument();
      expect(screen.queryByText(/risk_verdict/i)).not.toBeInTheDocument();
    } finally {
      native.slowRead.resolve(null);
    }
  });

  it("does not clear the ticket when the native reservation belongs to another request", async () => {
    localStorage.setItem(
      LATCH_KEY,
      JSON.stringify({
        requestId: "req-ours",
        summary: "BUY 1 NSE:INFY",
        latchedUtc: new Date().toISOString(),
        status: "unknown",
      }),
    );
    render(
      <App
        clientOverride={makeStubClient({
          clearOrderLatch: async () => ({ outcome: "owned_by_other", request_id: "req-other" }),
        })}
      />,
    );
    await waitFor(() => expect(screen.getByRole("button", { name: /Clear Latch/i })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: /Clear Latch/i }));
    await waitFor(() => expect(screen.getByText(/different request/i)).toBeInTheDocument());
    expect(JSON.parse(localStorage.getItem(LATCH_KEY) || "{}").requestId).toBe("req-ours");
    expect(screen.getByText(/TICKET LATCHED — UNKNOWN OUTCOME/i)).toBeInTheDocument();
  });

  it("keeps the newest owner registration when an older cleanup finishes late", async () => {
    let releaseUnregister!: () => void;
    const unregisterGate = new Promise<void>((resolve) => {
      releaseUnregister = resolve;
    });
    const ids = new Set<string>();
    let registers = 0;
    setWindowRegistryForTests({
      async register(windowId: string) {
        registers += 1;
        ids.add(windowId);
      },
      async unregister(windowId: string) {
        await unregisterGate;
        ids.delete(windowId);
      },
      async alive(windowId: string) {
        return ids.has(windowId);
      },
    });
    await registerLiveWindow("win-strict");
    unregisterLiveWindow("win-strict");
    await new Promise((resolve) => setTimeout(resolve, 0));
    const replaced = registerLiveWindow("win-strict");
    releaseUnregister();
    await replaced;
    expect(registers).toBe(2);
    expect(ids.has("win-strict")).toBe(true);
  });

  it("acknowledges one owner registration when React remounts the window effect", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const ids = new Set<string>();
    const seen: string[] = [];
    setWindowRegistryForTests({
      async register(windowId: string) {
        seen.push(windowId);
        await gate;
        ids.add(windowId);
      },
      async unregister(windowId: string) {
        ids.delete(windowId);
      },
      async alive(windowId: string) {
        return ids.has(windowId);
      },
    });
    let confirms = 0;
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok-strict",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(
      <StrictMode>
        <App clientOverride={client} />
      </StrictMode>,
    );
    await waitFor(() => expect(seen.length).toBeGreaterThan(0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    const counts = new Map<string, number>();
    for (const id of seen) counts.set(id, (counts.get(id) ?? 0) + 1);
    for (const count of counts.values()) expect(count).toBe(1);
    release();
    await waitFor(() => expect(ids.size).toBe(counts.size));
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
    expect(confirms).toBe(1);
    expect(ids.size).toBe(counts.size);
    for (const id of seen) expect(ids.has(id)).toBe(true);
  });

  it("does not send a stale preview if the draft changes while registration is pending", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    setWindowRegistryForTests({
      async register() {
        await gate;
      },
      unregister() {},
      async alive() {
        return true;
      },
    });
    let confirms = 0;
    const client = makeStubClient({
      getOrderLatch: async () => null,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        throw new Error("confirm must not be sent");
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1501.00" } });
    await waitFor(() => expect(screen.getByLabelText("Order price")).toHaveValue("1501.00"));
    release();
    await waitFor(() => expect(screen.getByText(/order NOT sent/i)).toBeInTheDocument());
    expect(screen.getByText(/Preview changed/i)).toBeInTheDocument();
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(confirms).toBe(0);
  });

  it("does not send an order if the ticket unmounts while registration is pending", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    setWindowRegistryForTests({
      async register() {
        await gate;
      },
      unregister() {},
      async alive() {
        return true;
      },
    });
    let confirms = 0;
    const client = makeStubClient({
      getOrderLatch: async () => null,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        throw new Error("confirm must not be sent");
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled());
    fireEvent.change(screen.getByLabelText("Workspace layout"), { target: { value: "investing" } });
    await waitFor(() => expect(screen.queryByRole("button", { name: /Confirm BUY/i })).not.toBeInTheDocument());
    release();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(confirms).toBe(0);
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
  });

  it("does not send an order if the linked symbol changes while registration is pending", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    setWindowRegistryForTests({
      async register() {
        await gate;
      },
      unregister() {},
      async alive() {
        return true;
      },
    });
    let confirms = 0;
    const client = makeStubClient({
      getOrderLatch: async () => null,
      onOrderPlace: (cmd) => {
        if (cmd.op === "order_place" && !cmd.confirm) return previewResponse();
        confirms += 1;
        throw new Error("confirm must not be sent");
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).toBeDisabled());
    fireEvent.click(screen.getByText("TCS"));
    await waitFor(() => expect(screen.getAllByText("NSE:TCS").length).toBeGreaterThan(0));
    release();
    await waitFor(() => expect(screen.getByText(/order NOT sent/i)).toBeInTheDocument());
    expect(screen.getByText(/Linked symbol changed/i)).toBeInTheDocument();
    expect(localStorage.getItem(LATCH_KEY)).toBeNull();
    expect(confirms).toBe(0);
  });

  it("sends a previewed order whose symbol was typed and differs from the linked selection", async () => {
    let sentSymbol = "";
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op !== "order_place") throw new Error(cmd.op);
        if (!cmd.confirm) return previewResponse();
        sentSymbol = cmd.tradingsymbol;
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok-typed-symbol",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.change(screen.getByLabelText("Order symbol"), { target: { value: "TCS" } });
    fireEvent.change(screen.getByLabelText("Order price"), { target: { value: "1500.00" } });
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
    expect(sentSymbol).toBe("TCS");
    expect(screen.queryByText(/Linked symbol changed/i)).not.toBeInTheDocument();
  });

  it("sends a palette order in the Options layout when the ticket link is a different symbol", async () => {
    let sentSymbol = "";
    const client = makeStubClient({
      getOrderLatch: async () => null,
      clearOrderLatch: async () => ({ outcome: "not_found" }),
      onOrderPlace: (cmd) => {
        if (cmd.op !== "order_place") throw new Error(cmd.op);
        if (!cmd.confirm) return previewResponse();
        sentSymbol = cmd.tradingsymbol;
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: "ok-palette-options",
          ok: true,
          exit_code: EXIT_CODES.OK,
          data: { preview: false },
        };
      },
    });
    render(<App clientOverride={client} />);
    await waitFor(() => expect(screen.getByLabelText("Workspace layout")).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText("Workspace layout"), { target: { value: "options" } });
    fireEvent.click(screen.getByText(/Palette/i));
    fireEvent.change(screen.getByLabelText("Command input"), { target: { value: "BUY NSE:TCS 5 LIMIT 3900.00" } });
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    await waitFor(() => expect(screen.getByLabelText("Order symbol")).toHaveValue("TCS"));
    await waitFor(() => expect(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Preview \(Dry-Run\)/i }));
    await waitFor(() => expect(screen.getByRole("button", { name: /Confirm BUY/i })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: /Confirm BUY/i }));
    await waitFor(() => expect(screen.getByText(/Order submitted/i)).toBeInTheDocument());
    expect(sentSymbol).toBe("TCS");
    expect(screen.queryByText(/Linked symbol changed/i)).not.toBeInTheDocument();
  });
});
