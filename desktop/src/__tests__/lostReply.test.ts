import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import cases from "../../../crates/om-ipc/tests/fixtures/lost_reply.json";
import { commandMayChangeOrders, createDefaultIpcClient } from "../services/ipcClient";
import { EXIT_CODES, type IpcCommand } from "../types/ipc";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async () => {
    throw new Error("connection closed");
  }),
}));

/**
 * Every command the desktop can send. The type check fails here when a command is added to or
 * removed from `IpcCommand`, and the tests below then hold it to the answer Rust gives.
 */
const SENT_BY_DESKTOP: Record<IpcCommand["op"], true> = {
  ping: true,
  doctor: true,
  session_status: true,
  session_login: true,
  session_premarket: true,
  session_logout: true,
  instruments_search: true,
  quote_get: true,
  quotes_batch: true,
  history_candles: true,
  history_health: true,
  order_place: true,
  order_modify: true,
  order_cancel: true,
  order_resolve_prior_day: true,
  order_settle_modify: true,
  order_list: true,
  positions: true,
  holdings: true,
  funds: true,
  risk_status: true,
  risk_halt: true,
  risk_resume: true,
  risk_flatten: true,
  risk_lock: true,
  risk_unlock: true,
  backup_create: true,
  backup_verify: true,
  reconcile_now: true,
};

const shared = cases
  .filter(({ command }) => command.op in SENT_BY_DESKTOP)
  .map(({ command, may_change_orders }) => ({
    name: `${command.op}${"confirm" in command ? ` (confirm: ${command.confirm})` : ""}`,
    command: command as unknown as IpcCommand,
    mayChangeOrders: may_change_orders,
  }));

describe("a lost reply", () => {
  beforeEach(() => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  });
  afterEach(() => {
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  it("is covered by a Rust answer for every command the desktop sends", () => {
    expect(new Set(shared.map(({ command }) => command.op))).toEqual(new Set(Object.keys(SENT_BY_DESKTOP)));
  });

  it.each(shared)("$name is judged as Rust judges it", async ({ command, mayChangeOrders }) => {
    expect(commandMayChangeOrders(command)).toBe(mayChangeOrders);

    const reply = await createDefaultIpcClient().call(command);
    expect(reply.ok).toBe(false);
    if (!mayChangeOrders) {
      expect(reply.exit_code).toBe(EXIT_CODES.INFRA_ERROR);
      return;
    }
    expect(reply.exit_code).toBe(EXIT_CODES.UNKNOWN_ORDER);
    expect(reply.error?.message).toMatch(
      command.op === "risk_halt" ? /HALT outcome is unconfirmed/ : /DO NOT resend/,
    );
  });
});
