import { invoke } from "@tauri-apps/api/core";
import {
  EXIT_CODES,
  IPC_SCHEMA_VERSION,
  type IpcCommand,
  type IpcResponse,
  type RuntimeEnvInfo,
  type TradingMode,
} from "../types/ipc";
import { createPreviewClient } from "./previewClient";

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export function commandMayChangeOrders(cmd: IpcCommand): boolean {
  if (cmd.op === "risk_halt") return true;
  if (cmd.op === "order_cancel" || cmd.op === "risk_flatten") return cmd.confirm;
  if (cmd.op === "order_place" || cmd.op === "order_modify") return cmd.confirm;
  return false;
}

export interface OpenPanelWindowOptions {
  layoutId?: string;
  slotId?: string;
  x?: number;
  y?: number;
  width?: number;
  height?: number;
}

export interface OrderLatchWire {
  request_id: string;
  summary: string;
  status: string;
  latched_utc: string;
}

/** A modify the native app is sending, or whose outcome it does not know. */
export interface ModifyReservationWire {
  internal_id: string;
  /** What was sent, in words. */
  summary: string;
  in_flight: boolean;
  sent_version: number | null;
}

/** Native `manual_clear` result. `not_found` means a definite finish already removed the record. */
export type OrderLatchClearResult =
  | { outcome: "cleared" }
  | { outcome: "not_found" }
  | { outcome: "owned_by_other"; request_id: string };

export interface IpcClient {
  readonly isPreview: boolean;
  getEnv(): Promise<RuntimeEnvInfo>;
  call<T = Record<string, unknown>>(command: IpcCommand): Promise<IpcResponse<T>>;
  openPanelWindow(
    panelId: string,
    title: string,
    linkGroup: string,
    exchange?: string,
    symbol?: string,
    opts?: OpenPanelWindowOptions,
  ): Promise<string | null>;
  closePanelWindow(slotId: string, layoutId?: string): Promise<void>;
  registerHaltShortcut(
    accelerator: string,
    mode: "Paper" | "Live",
  ): Promise<{ ok: boolean; error?: string }>;
  /** Resolves `null` when the store has no record. Rejects on a read error. */
  getOrderLatch?(accountId: string): Promise<OrderLatchWire | null>;
  clearOrderLatch?(accountId: string, requestId: string): Promise<OrderLatchClearResult>;
  /** Absent in the browser preview, where a modify always has a known outcome. */
  listModifyReservations?(accountId: string, mode: TradingMode): Promise<ModifyReservationWire[]>;
}

function createTauriClient(): IpcClient {
  return {
    isPreview: false,
    async getEnv() {
      return invoke<RuntimeEnvInfo>("get_runtime_env");
    },
    async call<T>(command: IpcCommand): Promise<IpcResponse<T>> {
      try {
        return await invoke<IpcResponse<T>>("ipc_call", { command });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        const isDecodeErr = /deserialize|invalid args|unknown variant|missing field/i.test(msg);
        const isUnknown = !isDecodeErr && commandMayChangeOrders(command);
        const isHalt = command.op === "risk_halt";
        return {
          schema_version: IPC_SCHEMA_VERSION,
          id: crypto.randomUUID(),
          ok: false,
          exit_code: isDecodeErr
            ? EXIT_CODES.INVALID_INPUT
            : isUnknown
              ? EXIT_CODES.UNKNOWN_ORDER
              : EXIT_CODES.INFRA_ERROR,
          error: {
            code: isDecodeErr
              ? "INVALID_COMMAND_ARGS"
              : isUnknown
                ? isHalt
                  ? "HALT_OUTCOME_UNKNOWN"
                  : "UNKNOWN_ORDER_STATE"
                : "TAURI_INVOKE_FAILED",
            message: isUnknown
              ? isHalt
                ? `${msg} — HALT outcome is unconfirmed — check Risk Status and press HALT again if needed.`
                : `${msg} — DO NOT resend. Check Orders or Reconcile first.`
              : msg,
            exit_code: isDecodeErr
              ? EXIT_CODES.INVALID_INPUT
              : isUnknown
                ? EXIT_CODES.UNKNOWN_ORDER
                : EXIT_CODES.INFRA_ERROR,
          },
        };
      }
    },
    async openPanelWindow(
      panelId: string,
      title: string,
      linkGroup: string,
      exchange?: string,
      symbol?: string,
      opts?: OpenPanelWindowOptions,
    ) {
      return invoke<string>("open_panel_window", {
        panelId,
        title,
        linkGroup,
        exchange,
        symbol,
        layoutId: opts?.layoutId,
        slotId: opts?.slotId,
        x: opts?.x,
        y: opts?.y,
        width: opts?.width,
        height: opts?.height,
      });
    },
    async closePanelWindow(slotId: string, layoutId?: string) {
      await invoke("close_panel_window", { slotId, layoutId });
    },
    async registerHaltShortcut(accelerator: string, mode: "Paper" | "Live") {
      try {
        await invoke("register_halt_shortcut", { accelerator, mode });
        return { ok: true };
      } catch (err) {
        return { ok: false, error: err instanceof Error ? err.message : String(err) };
      }
    },
    async getOrderLatch(accountId: string) {
      return invoke<OrderLatchWire | null>("get_order_latch", { accountId });
    },
    async clearOrderLatch(accountId: string, requestId: string) {
      return invoke<OrderLatchClearResult>("clear_order_latch", { accountId, requestId });
    },
    async listModifyReservations(accountId: string, mode: TradingMode) {
      return invoke<ModifyReservationWire[]>("list_modify_reservations", { accountId, mode });
    },
  };
}

export function createDefaultIpcClient(): IpcClient {
  return isTauriRuntime() ? createTauriClient() : createPreviewClient();
}
