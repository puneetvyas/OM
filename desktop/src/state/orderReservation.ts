import { useCallback, useMemo, useRef, useState } from "react";
import { windowRegistration } from "./desktopWindows";
import type { IpcClient } from "../services/ipcClient";
import {
  clearLatch,
  forceUnknownLatch,
  noteDispatchSettled as noteLatchSettled,
  reconcileRejectedLatch as reconcileRejectedReservation,
  refreshLatchFromNative,
  tryAcquireLatch,
  updateLatchStatus,
  type LatchAcquireResult,
  type UnknownLatchEntry,
} from "../services/orderDispatch";

/**
 * Visible order latch for one account.
 * The confirm sequence itself lives in `services/orderDispatch.ts`. This hook only holds the React state.
 * Effects that reload it stay on the provider so their order does not change.
 */
export function useOrderReservation(client: IpcClient, accountId: string) {
  const windowInstanceId = useMemo(() => crypto.randomUUID(), []);
  const accountIdRef = useRef(accountId);
  accountIdRef.current = accountId;
  const [activeUnknownLatch, setActiveUnknownLatch] = useState<UnknownLatchEntry | null>(null);

  const tryAcquireUnknownLatch = useCallback(
    (entry: UnknownLatchEntry): LatchAcquireResult =>
      tryAcquireLatch(accountId, windowInstanceId, entry, setActiveUnknownLatch),
    [accountId, windowInstanceId],
  );

  const updateUnknownLatch = useCallback(
    (requestId: string, status: "in_flight" | "unknown") => {
      updateLatchStatus(accountId, requestId, status, setActiveUnknownLatch);
    },
    [accountId],
  );

  const forceLatchUnknownOrder = useCallback(
    (entry: UnknownLatchEntry) => {
      forceUnknownLatch(accountId, windowInstanceId, entry, setActiveUnknownLatch);
    },
    [accountId, windowInstanceId],
  );

  const reconcileRejectedLatch = useCallback(
    (rejectedRequestId: string) =>
      reconcileRejectedReservation(
        accountId,
        rejectedRequestId,
        client.getOrderLatch?.bind(client),
        setActiveUnknownLatch,
      ),
    [accountId, client],
  );

  const clearUnknownLatch = useCallback(
    (expectedRequestId?: string) =>
      clearLatch(
        accountId,
        expectedRequestId,
        client.clearOrderLatch?.bind(client),
        setActiveUnknownLatch,
      ),
    [accountId, client],
  );

  const awaitWindowRegistration = useCallback(
    () => windowRegistration(windowInstanceId),
    [windowInstanceId],
  );

  const noteDispatchSettled = useCallback((requestId: string, outcome: "accepted" | "refused") => {
    noteLatchSettled(accountIdRef.current, requestId, outcome, setActiveUnknownLatch);
  }, []);

  const refreshNativeOrderLatch = useCallback(
    () => refreshLatchFromNative(() => accountIdRef.current, client.getOrderLatch?.bind(client), setActiveUnknownLatch),
    [client],
  );

  return {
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
  };
}
