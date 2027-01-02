import { useCallback, useEffect, useRef, useState } from "react";
import { isTauriRuntime, type IpcClient, type ModifyReservationWire } from "../services/ipcClient";
import type { TradingMode } from "../types/ipc";
import { subscribeUntilCleanup } from "./tauriListen";

/** Another running copy of the app sends no events here, so its changes are found by asking. */
const REFRESH_MS = 3000;

export interface ModifyReservations {
  /** The modify of this order that is being sent or has an unknown outcome, if any. */
  find(internalId: string): ModifyReservationWire | undefined;
  /** Set when the native records could not be read. No modify may be offered then. */
  error: string | null;
  refresh(): Promise<void>;
}

/**
 * Shows which orders have an unsettled modify. The native app keeps the records and refuses a second
 * modify itself, so a late or missed refresh here never lets one through.
 */
export function useModifyReservations(client: IpcClient, accountId: string, mode: TradingMode): ModifyReservations {
  const [records, setRecords] = useState<ModifyReservationWire[]>([]);
  const [error, setError] = useState<string | null>(null);
  const latestRead = useRef(0);

  const refresh = useCallback(async () => {
    const read = ++latestRead.current;
    if (!accountId || !client.listModifyReservations) return;
    try {
      const listed = await client.listModifyReservations(accountId, mode);
      if (read !== latestRead.current) return;
      setRecords(listed);
      setError(null);
    } catch (err) {
      if (read !== latestRead.current) return;
      setError(err instanceof Error ? err.message : String(err));
    }
  }, [client, accountId, mode]);

  useEffect(() => {
    setRecords([]);
    setError(null);
    void refresh();
    const timer = window.setInterval(() => void refresh(), REFRESH_MS);
    const stopListening = isTauriRuntime()
      ? subscribeUntilCleanup("om://modify-reservations", () => void refresh(), () => void refresh())
      : undefined;
    return () => {
      latestRead.current += 1;
      window.clearInterval(timer);
      stopListening?.();
    };
  }, [refresh]);

  const find = useCallback((internalId: string) => records.find((r) => r.internal_id === internalId), [records]);
  return { find, error, refresh };
}
