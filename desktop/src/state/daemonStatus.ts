import { useCallback, useState } from "react";
import type { IpcClient } from "../services/ipcClient";
import type { FeedHealth, HaltReportWire, IpcResponse, RuntimeEnvInfo, TradingMode } from "../types/ipc";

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

export function summarizeHaltResponse(resp: IpcResponse): HaltAlertState {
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

/** Daemon connection, header risk, and Halt alert. No effects: the provider keeps those in order. */
export function useDaemonStatus(client: IpcClient) {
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
  const [riskState, setRiskState] = useState<{
    isHalted: boolean;
    isLocked: boolean;
    haltReason: string | null;
  } | null>(null);
  const [sessionState, setSessionState] = useState("Connecting");
  const [feedHealth, setFeedHealth] = useState<FeedHealth | "Unknown" | "Unavailable">("Unknown");
  const [emergencyModal, setEmergencyModal] = useState<EmergencyModalState>({ kind: "none" });
  const [haltAlert, setHaltAlert] = useState<HaltAlertState | null>(null);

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

  return {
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
  };
}
