import { emit } from "@tauri-apps/api/event";
import { ownerWindowIsAlive } from "../state/desktopWindows";
import { isTauriRuntime, type OrderLatchWire } from "./ipcClient";
import { EXIT_CODES, type IpcResponse, type PlaceOrderParams } from "../types/ipc";

/**
 * Order reservation rules for one account.
 * No React: callers pass the account, the window, and a function that shows the resulting latch.
 * States are `in_flight` (dispatch started), `unknown` (reply lost), and `abandoned` (owner gone).
 */

const LATCH_KEY_PREFIX = "om-desktop-latch-v1:";

export interface UnknownLatchEntry {
  requestId: string;
  summary: string;
  latchedUtc: string;
  status?: "in_flight" | "abandoned" | "unknown";
  ownerWindowId?: string;
  /** True only after a native read has shown this request. Until then a null read must not delete it. */
  nativeAck?: boolean;
  /** Set when this window has already seen a definite dispatch result, before cleanup. */
  dispatchSettled?: "accepted" | "refused";
}

export type LatchAcquireResult =
  | { ok: true }
  | { ok: false; error: string; existing?: UnknownLatchEntry };

export type ShowLatch = (entry: UnknownLatchEntry | null) => void;

export function latchStorageKey(accountId: string): string {
  return `${LATCH_KEY_PREFIX}${accountId}`;
}

export function loadLatchForAccount(accountId: string): UnknownLatchEntry | null {
  if (!accountId) return null;
  try {
    const raw = localStorage.getItem(latchStorageKey(accountId));
    if (!raw) return null;
    return JSON.parse(raw) as UnknownLatchEntry;
  } catch {
    return null;
  }
}

export function saveLatchForAccount(accountId: string, entry: UnknownLatchEntry | null): void {
  if (!accountId) return;
  try {
    if (entry) localStorage.setItem(latchStorageKey(accountId), JSON.stringify(entry));
    else localStorage.removeItem(latchStorageKey(accountId));
  } catch {
    // Ignore storage issues.
  }
}

function mapNativeLatch(nativeLatch: OrderLatchWire, ownerWindowId?: string): UnknownLatchEntry {
  const status =
    nativeLatch.status === "in_flight"
      ? "in_flight"
      : nativeLatch.status === "abandoned"
        ? "abandoned"
        : "unknown";
  return {
    requestId: nativeLatch.request_id,
    summary: nativeLatch.summary,
    latchedUtc: nativeLatch.latched_utc,
    status,
    ownerWindowId,
    nativeAck: true,
  };
}

function sameLatch(a: UnknownLatchEntry, b: UnknownLatchEntry): boolean {
  return (
    a.requestId === b.requestId &&
    a.summary === b.summary &&
    a.latchedUtc === b.latchedUtc &&
    a.status === b.status &&
    a.ownerWindowId === b.ownerWindowId &&
    a.nativeAck === b.nativeAck &&
    a.dispatchSettled === b.dispatchSettled
  );
}

function sameStoredLatch(a: UnknownLatchEntry | null, b: UnknownLatchEntry | null): boolean {
  if (!a || !b) return a === b;
  return sameLatch(a, b);
}

// A local unknown outcome for this request stays until the operator clears it.
// A still-live native reservation must not turn that latch back into `in_flight`.
function preservedUnknownLatch(
  current: UnknownLatchEntry | null,
  mapped: UnknownLatchEntry,
): UnknownLatchEntry | null {
  if (
    current &&
    current.requestId === mapped.requestId &&
    current.status === "unknown" &&
    mapped.status === "in_flight"
  ) {
    return current;
  }
  return null;
}

function publishLatch(accountId: string, latched: boolean): void {
  if (!isTauriRuntime()) return;
  void emit("om://unknown-latch", { accountId, latched });
}

// Atomic fail-closed reservation: refuses if storage fails OR another request already holds it.
export function tryAcquireLatch(
  accountId: string,
  windowId: string,
  entry: UnknownLatchEntry,
  show: ShowLatch,
): LatchAcquireResult {
  if (!accountId) return { ok: false, error: "Account not resolved yet" };
  const existing = loadLatchForAccount(accountId);
  if (existing && existing.requestId !== entry.requestId) {
    show(existing);
    return {
      ok: false,
      error: `Another unresolved order (${existing.summary}, req=${existing.requestId}) already holds the dispatch lock.`,
      existing,
    };
  }
  const ownedEntry: UnknownLatchEntry = {
    ...entry,
    ownerWindowId: windowId,
    nativeAck: false,
  };
  try {
    localStorage.setItem(latchStorageKey(accountId), JSON.stringify(ownedEntry));
    const verify = loadLatchForAccount(accountId);
    if (!verify || verify.requestId !== ownedEntry.requestId) {
      return { ok: false, error: "Order reservation verification failed (concurrent write detected)." };
    }
  } catch (err) {
    return {
      ok: false,
      error: `Could not persist durable order reservation (${err instanceof Error ? err.message : String(err)}); order NOT sent.`,
    };
  }
  show(ownedEntry);
  publishLatch(accountId, true);
  return { ok: true };
}

export function updateLatchStatus(
  accountId: string,
  requestId: string,
  status: "in_flight" | "unknown",
  show: ShowLatch,
): void {
  if (!accountId) return;
  const existing = loadLatchForAccount(accountId);
  if (!existing || existing.requestId !== requestId) return;
  const updated: UnknownLatchEntry = { ...existing, status };
  saveLatchForAccount(accountId, updated);
  show(updated);
  publishLatch(accountId, true);
}

// Unconditionally persists an exit-7 unknown-outcome latch even if localStorage was overwritten.
export function forceUnknownLatch(
  accountId: string,
  windowId: string,
  entry: UnknownLatchEntry,
  show: ShowLatch,
): void {
  if (!accountId) return;
  const ownedEntry: UnknownLatchEntry = { ...entry, status: "unknown", ownerWindowId: windowId };
  saveLatchForAccount(accountId, ownedEntry);
  show(ownedEntry);
  publishLatch(accountId, true);
}

// Replaces a rejected optimistic local latch with the authoritative native holder,
// never erasing an unrelated request's latch. A local unknown outcome for the same
// request is kept, same as a native refresh.
export async function reconcileRejectedLatch(
  accountId: string,
  rejectedRequestId: string,
  readNative: ((accountId: string) => Promise<OrderLatchWire | null>) | undefined,
  show: ShowLatch,
): Promise<void> {
  if (!accountId) return;
  if (readNative) {
    try {
      const nativeLatch = await readNative(accountId);
      if (nativeLatch) {
        const local = loadLatchForAccount(accountId);
        const ownerWindowId = local?.requestId === nativeLatch.request_id ? local.ownerWindowId : undefined;
        const mapped = mapNativeLatch(nativeLatch, ownerWindowId);
        const preserved = preservedUnknownLatch(local, mapped);
        if (preserved) {
          show(preserved);
          return;
        }
        saveLatchForAccount(accountId, mapped);
        show(mapped);
        return;
      }
    } catch {
      // Fall through to local cleanup of ONLY the rejected optimistic entry.
    }
  }
  const local = loadLatchForAccount(accountId);
  if (local && local.requestId === rejectedRequestId) {
    saveLatchForAccount(accountId, null);
    show(null);
  } else {
    show(local);
  }
}

// Clears the matching local latch when native confirms `cleared` or `not_found`.
// `not_found` is success: a definite finish already removed the reservation.
// Refuses `owned_by_other`, a live dispatch, and read/write errors.
export async function clearLatch(
  accountId: string,
  expectedRequestId: string | undefined,
  clearNative:
    | ((accountId: string, requestId: string) => Promise<{ outcome: string }>)
    | undefined,
  show: ShowLatch,
): Promise<{ ok: boolean; error?: string }> {
  if (!accountId) return { ok: false, error: "Account not resolved yet" };
  if (expectedRequestId && clearNative) {
    try {
      const cleared = await clearNative(accountId, expectedRequestId);
      if (cleared.outcome === "owned_by_other") {
        return {
          ok: false,
          error: "Native latch belongs to a different request or could not be cleared.",
        };
      }
    } catch (err) {
      return {
        ok: false,
        error: `Failed to clear native order latch: ${err instanceof Error ? err.message : String(err)}`,
      };
    }
  }
  const existing = loadLatchForAccount(accountId);
  if (existing && expectedRequestId && existing.requestId !== expectedRequestId) {
    return { ok: false, error: "Stored latch belongs to a different request" };
  }
  saveLatchForAccount(accountId, null);
  show(null);
  publishLatch(accountId, false);
  return { ok: true };
}

// Records the daemon's definite result before cleanup. A later empty native read can then
// release this latch even while this window is still open.
export function noteDispatchSettled(
  accountId: string,
  requestId: string,
  outcome: "accepted" | "refused",
  show: ShowLatch,
): void {
  if (!accountId) return;
  const existing = loadLatchForAccount(accountId);
  if (!existing || existing.requestId !== requestId) return;
  const updated: UnknownLatchEntry = { ...existing, dispatchSettled: outcome };
  saveLatchForAccount(accountId, updated);
  show(updated);
}

// Native record wins when present, except a locally recorded `unknown` outcome for the same
// request. A live native reservation must not turn that latch back into `in_flight`: the next
// empty read would then drop it. A read error keeps the local latch. A null store releases
// `in_flight` only when this window already saw that native record, the dispatch result was
// recorded, or the owner window is gone. `unknown` and `abandoned` stay until the operator clears them.
// Operator clear still asks native first, so a live dispatch lease is refused.
export async function refreshLatchFromNative(
  accountId: () => string,
  readNative: ((accountId: string) => Promise<OrderLatchWire | null>) | undefined,
  show: ShowLatch,
): Promise<void> {
  const id = accountId();
  if (!id || !readNative) return;
  // A read that started against an older latch must not clobber a reservation written while it was in flight.
  const observed = loadLatchForAccount(id);
  let nativeLatch: OrderLatchWire | null;
  try {
    nativeLatch = await readNative(id);
  } catch {
    return;
  }
  if (accountId() !== id) return;
  const current = loadLatchForAccount(id);
  if (!sameStoredLatch(observed, current)) return;
  const releaseLocal = () => {
    saveLatchForAccount(id, null);
    show(null);
    publishLatch(id, false);
  };
  if (nativeLatch) {
    const ownerWindowId = current?.requestId === nativeLatch.request_id ? current.ownerWindowId : undefined;
    const mapped = mapNativeLatch(nativeLatch, ownerWindowId);
    const preserved = preservedUnknownLatch(current, mapped);
    if (preserved) {
      show(preserved);
      return;
    }
    if (!current || !sameLatch(current, mapped)) {
      saveLatchForAccount(id, mapped);
      publishLatch(id, true);
    }
    show(mapped);
    return;
  }
  if (!current) return;
  if (current.dispatchSettled || (current.status === "in_flight" && current.nativeAck)) {
    releaseLocal();
    return;
  }
  if (current.status !== "in_flight") return;
  if (await ownerWindowIsAlive(current.ownerWindowId)) return;
  if (accountId() !== id) return;
  if (!sameStoredLatch(current, loadLatchForAccount(id))) return;
  releaseLocal();
}

export type ConfirmResult =
  | { state: "unmounted" }
  | {
      state: "settled";
      error: { text: string; isUnknown: boolean } | null;
      success: string | null;
      clearPreview: boolean;
      rotateRequestId: boolean;
      /** The caller shows this outcome, then reads the native reservation. */
      readNative: boolean;
    };

export interface ConfirmDispatch {
  isMounted(): boolean;
  linkedAtClick: { exchange: string; tradingsymbol: string };
  linkedNow(): { exchange: string; tradingsymbol: string };
  draftKey(): string;
  previewedKey(): string | null;
  previewedParams(): PlaceOrderParams | null;
  fallbackRequestId: string;
  mode: string;
  awaitWindowRegistration(): Promise<void>;
  tryAcquire(entry: UnknownLatchEntry): LatchAcquireResult;
  place(params: PlaceOrderParams): Promise<IpcResponse<Record<string, unknown>>>;
  forceUnknown(entry: UnknownLatchEntry): void;
  reconcileRejected(requestId: string): Promise<void>;
  noteSettled(requestId: string, outcome: "accepted" | "refused"): void;
  clear(requestId: string): Promise<{ ok: boolean; error?: string }>;
  refreshHeader(): void;
}

/** Runs one confirmed preview. The ticket renders the returned state and does not decide the reservation rules. */
export async function confirmPreviewedOrder(dispatch: ConfirmDispatch): Promise<ConfirmResult> {
  const blocked = (
    text: string,
    isUnknown: boolean,
    clearPreview = false,
    rotateRequestId = false,
    success: string | null = null,
    readNative = false,
  ): ConfirmResult => ({
    state: "settled",
    error: { text, isUnknown },
    success,
    clearPreview,
    rotateRequestId,
    readNative,
  });

  try {
    await dispatch.awaitWindowRegistration();
  } catch (err) {
    if (!dispatch.isMounted()) return { state: "unmounted" };
    return blocked(
      `Could not register this window (${err instanceof Error ? err.message : String(err)}); order NOT sent.`,
      true,
    );
  }
  // The click's ticket may have unmounted, or the linked symbol may have changed without a draft edit.
  if (!dispatch.isMounted()) return { state: "unmounted" };
  const params = dispatch.previewedParams();
  if (!params || dispatch.previewedKey() == null || dispatch.previewedKey() !== dispatch.draftKey()) {
    return blocked("Preview changed while registering this window; order NOT sent.", false);
  }
  const linkedNow = dispatch.linkedNow();
  if (
    linkedNow.exchange !== dispatch.linkedAtClick.exchange ||
    linkedNow.tradingsymbol !== dispatch.linkedAtClick.tradingsymbol
  ) {
    return blocked("Linked symbol changed while registering this window; order NOT sent.", false);
  }
  const reqId = params.request_id || dispatch.fallbackRequestId;
  const summary = `${params.side} ${params.quantity} ${params.exchange}:${params.tradingsymbol}`;
  // Atomically acquire durable per-account reservation BEFORE dispatch; refuse send if acquisition fails.
  const acquired = dispatch.tryAcquire({
    requestId: reqId,
    summary,
    latchedUtc: new Date().toISOString(),
    status: "in_flight",
  });
  if (!acquired.ok) return blocked(acquired.error, true);

  let resp: IpcResponse<Record<string, unknown>>;
  try {
    resp = await dispatch.place(params);
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    // A thrown placement has no reply. Native may already have accepted the order and
    // dropped its reservation, so the latch stays unknown until the operator clears it.
    dispatch.forceUnknown({
      requestId: reqId,
      summary,
      latchedUtc: new Date().toISOString(),
      status: "unknown",
    });
    if (!dispatch.isMounted()) return { state: "unmounted" };
    return blocked(`UNKNOWN ORDER STATE: ${detail} — DO NOT resend. Check Orders.`, true, true);
  }
  if (!resp.ok) {
    const isUnknown = resp.exit_code === EXIT_CODES.UNKNOWN_ORDER;
    if (isUnknown) {
      // ALWAYS latch exit-7 outcomes even if another window overwrote or cleared localStorage.
      dispatch.forceUnknown({
        requestId: reqId,
        summary,
        latchedUtc: new Date().toISOString(),
        status: "unknown",
      });
    } else if (resp.error?.code === "ORDER_DISPATCH_IN_FLIGHT" || resp.error?.code === "ORDER_LATCH_STORE_ERROR") {
      // Replace rejected optimistic latch with authoritative native holder without touching unrelated locks.
      await dispatch.reconcileRejected(reqId);
    } else {
      dispatch.noteSettled(reqId, "refused");
      const cleared = await dispatch.clear(reqId);
      const outcome = `[exit ${resp.exit_code}] ${resp.error?.message || "Order refused"}`;
      // Definite refusal (2/3/4/5): rotate request_id so retries start a fresh intent.
      return blocked(
        cleared.ok ? outcome : `${outcome} — ${cleared.error || "Failed to clear native order latch"}`,
        !cleared.ok,
        true,
        cleared.ok && resp.exit_code !== EXIT_CODES.INFRA_ERROR,
        null,
        !cleared.ok,
      );
    }
    return blocked(
      isUnknown
        ? `UNKNOWN ORDER STATE (exit 7, request_id=${reqId}): ${resp.error?.message || "Reply lost"} — DO NOT resend. Check Orders / Reconcile.`
        : `[exit ${resp.exit_code}] ${resp.error?.message || "Order refused"}`,
      isUnknown,
      true,
    );
  }
  // The daemon already accepted the order. Report that and drop the used preview even if
  // cleanup fails; a remaining reservation keeps the ticket blocked until a native read agrees.
  dispatch.noteSettled(reqId, "accepted");
  const cleared = await dispatch.clear(reqId);
  dispatch.refreshHeader();
  return {
    state: "settled",
    error: cleared.ok ? null : { text: cleared.error || "Failed to clear native order latch", isUnknown: true },
    success: `Order submitted (${dispatch.mode}): ${summary} (req=${reqId})`,
    clearPreview: true,
    rotateRequestId: true,
    readNative: !cleared.ok,
  };
}
