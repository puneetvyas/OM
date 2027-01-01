import { useEffect, useState } from "react";
import { isPositiveDecimalString } from "../services/format";
import { useWorkspace } from "../state/workspaceStore";
import { EXIT_CODES, normalizeOrderState, type Exchange, type OrderWireRow } from "../types/ipc";

const VALID_EXCHANGES: readonly Exchange[] = ["NSE", "BSE", "NFO", "BFO", "CDS", "MCX"];

/**
 * Safety modals:
 * - Independent Halt alert modal (`C1-8`: never overwritten by Unlock/Flatten completions!)
 * - Confirmed Flatten (`C1-12`, `X1-5`, `C2-4`: derives warnings from `flatten_error`, `blocked_or_warn_legs`, `still_waiting_legs`)
 * - Confirmed Cancel All (`X2-1`: distinguishes withdrawn, deferred, broker-accepted, failed, and unknown)
 * - Confirmed Resume (`STP-5`) & Unlock (`SEC-2`)
 */
export function EmergencyModals() {
  const ws = useWorkspace();
  const [note, setNote] = useState("");
  const [flattenAll, setFlattenAll] = useState(true);
  const [symbolsInput, setSymbolsInput] = useState("");
  const [limitsInput, setLimitsInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const modal = ws.emergencyModal;

  useEffect(() => {
    setNote("");
    setFlattenAll(true);
    setSymbolsInput("");
    setLimitsInput("");
    setError(null);
    setBusy(false);
  }, [modal.kind]);

  const close = () => {
    setNote("");
    setFlattenAll(true);
    setSymbolsInput("");
    setLimitsInput("");
    setError(null);
    setBusy(false);
    ws.setEmergencyModal({ kind: "none" });
  };

  // Dedicated independent Halt alert renders ABOVE any other modal (`C1-8`).
  const haltDialog = ws.haltAlert ? (
    <div className="modal-backdrop" role="dialog" aria-label={ws.haltAlert.title} style={{ zIndex: 200 }}>
      <div className="modal">
        <div className="row" style={{ justifyContent: "space-between" }}>
          <strong>{ws.haltAlert.title}</strong>
          <button type="button" className="btn-xs" onClick={ws.clearHaltAlert}>Acknowledge</button>
        </div>
        {ws.haltAlert.warning && (
          <div className="alert err" role="alert">
            <strong>WARNING:</strong> {ws.haltAlert.warning}
          </div>
        )}
        <pre className="mono" style={{ fontSize: 11, maxHeight: 320, overflow: "auto", margin: 0 }}>
          {JSON.stringify(ws.haltAlert.payload, null, 2)}
        </pre>
        <div className="row" style={{ justifyContent: "flex-end" }}>
          <button type="button" className="btn-primary" onClick={ws.clearHaltAlert}>Acknowledge</button>
        </div>
      </div>
    </div>
  ) : null;

  if (modal.kind === "none") return haltDialog;

  if (modal.kind === "result") {
    return (
      <>
        <div className="modal-backdrop" role="dialog" aria-label={modal.title || "Result"}>
          <div className="modal">
            <div className="row" style={{ justifyContent: "space-between" }}>
              <strong>{modal.title || "Operation Result"}</strong>
              <button type="button" className="btn-xs" onClick={close}>Close</button>
            </div>
            {modal.warning && (
              <div className="alert err" role="alert">
                <strong>WARNING:</strong> {modal.warning}
              </div>
            )}
            <pre className="mono" style={{ fontSize: 11, maxHeight: 320, overflow: "auto", margin: 0 }}>
              {JSON.stringify(modal.payload, null, 2)}
            </pre>
            <div className="row" style={{ justifyContent: "flex-end" }}>
              <button type="button" className="btn-primary" onClick={close}>OK</button>
            </div>
          </div>
        </div>
        {haltDialog}
      </>
    );
  }

  const parseSymbols = (): { ok: true; value: Array<[Exchange, string]> | null } | { ok: false; error: string } => {
    if (flattenAll) return { ok: true, value: null };
    const rawParts = symbolsInput.split(",").map((s) => s.trim()).filter(Boolean);
    if (rawParts.length === 0) {
      return { ok: false, error: "Enter at least one EXCHANGE:SYMBOL or choose Flatten ALL positions." };
    }
    const out: Array<[Exchange, string]> = [];
    for (const raw of rawParts) {
      const up = raw.toUpperCase();
      if (up.includes(":")) {
        const parts = up.split(":");
        if (parts.length !== 2 || !parts[0] || !parts[1]) {
          return { ok: false, error: `Malformed symbol '${raw}' (expected EXCHANGE:SYMBOL)` };
        }
        if (!VALID_EXCHANGES.includes(parts[0] as Exchange)) {
          return { ok: false, error: `Invalid exchange '${parts[0]}' in '${raw}'` };
        }
        out.push([parts[0] as Exchange, parts[1]]);
      } else {
        out.push(["NSE", up]);
      }
    }
    return { ok: true, value: out };
  };

  const parseBoundedLimits = (): { ok: true; value: Record<string, string> | null } | { ok: false; error: string } => {
    if (!limitsInput.trim()) return { ok: true, value: null };
    const rawPairs = limitsInput.split(",").map((p) => p.trim()).filter(Boolean);
    if (rawPairs.length === 0) {
      return { ok: false, error: "Bounded limit list contains only delimiters; clear the field or enter EXCHANGE:SYMBOL=PRICE." };
    }
    const bounded: Record<string, string> = {};
    for (const pair of rawPairs) {
      const eq = pair.indexOf("=");
      if (eq <= 0) {
        return { ok: false, error: `Invalid bounded limit '${pair}' (expected EXCHANGE:SYMBOL=PRICE)` };
      }
      const key = pair.slice(0, eq).trim().toUpperCase();
      const val = pair.slice(eq + 1).trim();
      const keyParts = key.split(":");
      if ((keyParts.length !== 2 && keyParts.length !== 3) || !VALID_EXCHANGES.includes(keyParts[0] as Exchange) || !keyParts[1]) {
        return { ok: false, error: `Invalid bounded limit key '${key}'` };
      }
      if (!isPositiveDecimalString(val)) {
        return { ok: false, error: `Bounded limit price for '${key}' must be a positive decimal (got '${val}')` };
      }
      bounded[key] = val;
    }
    return { ok: true, value: bounded };
  };

  const submitFlatten = async () => {
    setError(null);
    const parsedSyms = parseSymbols();
    if (!parsedSyms.ok) {
      setError(parsedSyms.error);
      return;
    }
    const parsedLimits = parseBoundedLimits();
    if (!parsedLimits.ok) {
      setError(parsedLimits.error);
      return;
    }
    if (parsedLimits.value && !note.trim()) {
      setError("An operator-entered audit note is required when specifying bounded limit prices.");
      return;
    }
    setBusy(true);
    try {
      const resp = await ws.client.call<Record<string, unknown>>({
        op: "risk_flatten",
        account_id: ws.env.account_id,
        mode: ws.mode,
        confirm: true,
        note: note.trim() || null,
        symbols: parsedSyms.value,
        bounded_limit_prices: parsedLimits.value,
      });
      void ws.refreshHeaderStatus();
      // Derive prominent Flatten warnings from `flatten_error`, `blocked_or_warn_legs`, `still_waiting_legs` (`C2-4`).
      const warnings: string[] = [];
      if (!resp.ok) {
        warnings.push(resp.error?.message || "Flatten failed");
      } else if (resp.data) {
        const flattenErr = resp.data.flatten_error;
        if (flattenErr) warnings.push(`Flatten error: ${String(flattenErr)}`);
        const blocked = resp.data.blocked_or_warn_legs;
        if (Array.isArray(blocked) && blocked.length > 0) warnings.push(`${blocked.length} blocked/warning leg(s)`);
        const waiting = resp.data.still_waiting_legs;
        if (Array.isArray(waiting) && waiting.length > 0) warnings.push(`${waiting.length} leg(s) still waiting`);
      }
      ws.setEmergencyModal({
        kind: "result",
        title: !resp.ok
          ? `Flatten Error (exit ${resp.exit_code})`
          : warnings.length > 0
            ? "Flatten Completed WITH WARNINGS"
            : "Flatten Result",
        warning: warnings.length > 0 ? warnings.join(" · ") : null,
        payload: resp,
      });
    } finally {
      setBusy(false);
    }
  };

  const submitCancelAll = async () => {
    setBusy(true);
    setError(null);
    try {
      const listResp = await ws.client.call<{ orders?: OrderWireRow[] }>({
        op: "order_list",
        account_id: ws.env.account_id,
        mode: ws.mode,
        open_only: true,
        limit: 200,
      });
      if (!listResp.ok || !listResp.data?.orders) {
        setError(listResp.error?.message || "Could not load open orders");
        return;
      }
      const cancellable = listResp.data.orders.filter((o) => normalizeOrderState(o.state).isCancellable);
      type CancelStatus = "withdrawn" | "broker_accepted" | "deferred" | "unknown" | "failed";
      const outcomes: Array<{ internal_id: string; symbol: string; status: CancelStatus; exit_code: number; message?: string }> = [];
      for (const o of cancellable) {
        const r = await ws.client.call<Record<string, unknown>>({
          op: "order_cancel",
          account_id: ws.env.account_id,
          mode: ws.mode,
          internal_id: o.internal_id,
          reason: note.trim() || "Operator cancel all",
          confirm: true,
        });
        let status: CancelStatus = "unknown";
        if (!r.ok) {
          status = r.exit_code === EXIT_CODES.UNKNOWN_ORDER ? "unknown" : "failed";
        } else if (r.data?.status === "withdrawn") {
          status = "withdrawn";
        } else if (r.data?.status === "cancel_submitted" && r.data?.broker_accepted === true) {
          status = "broker_accepted";
        } else if (r.data?.status === "cancel_submitted" && r.data?.broker_accepted === false) {
          // Deferred cancel latch: order is NOT yet confirmed cancelled at broker (`X2-1`).
          status = "deferred";
        } else {
          // Fail closed on any unrecognized successful envelope (`X2-1`).
          status = "unknown";
        }
        outcomes.push({
          internal_id: o.internal_id,
          symbol: `${o.exchange}:${o.tradingsymbol}`,
          status,
          exit_code: r.exit_code,
          message: r.error?.message,
        });
      }
      const attention = outcomes.filter((o) => o.status === "deferred" || o.status === "failed" || o.status === "unknown");
      ws.setEmergencyModal({
        kind: "result",
        title: attention.length > 0 ? "Cancel All Requires Attention" : "Cancel All Result",
        warning:
          attention.length > 0
            ? `${attention.length} order(s) not confirmed cancelled (${attention.map((a) => `${a.symbol}:${a.status}`).join(", ")})`
            : null,
        payload: { count: outcomes.length, outcomes },
      });
    } finally {
      setBusy(false);
    }
  };

  const submitResume = async () => {
    if (!note.trim()) {
      setError("A non-empty reason note is required to Resume.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const resp = await ws.client.call({
        op: "risk_resume",
        account_id: ws.env.account_id,
        mode: ws.mode,
        confirm: true,
        note: note.trim(),
      });
      void ws.refreshHeaderStatus();
      if (!resp.ok) {
        setError(resp.error?.message || "Resume failed");
        return;
      }
      close();
    } finally {
      setBusy(false);
    }
  };

  const submitUnlock = async () => {
    if (!note.trim()) {
      setError("A non-empty note is required to Unlock.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const resp = await ws.client.call({
        op: "risk_unlock",
        account_id: ws.env.account_id,
        mode: ws.mode,
        confirm: true,
        note: note.trim(),
      });
      void ws.refreshHeaderStatus();
      if (!resp.ok) {
        setError(resp.error?.message || "Unlock refused (check OS device authentication)");
        return;
      }
      close();
    } finally {
      setBusy(false);
    }
  };

  const selectedCount = symbolsInput.split(",").map((s) => s.trim()).filter(Boolean).length;
  const flattenBtnLabel = flattenAll
    ? "FLATTEN ALL POSITIONS"
    : `FLATTEN ${selectedCount || 0} SELECTED SYMBOL(S)`;

  return (
    <>
      <div className="modal-backdrop" role="dialog" aria-label={`Confirm ${modal.kind}`}>
        <div className="modal">
          <strong>
            {modal.kind === "flatten" && "Confirm FLATTEN (Halts & Closes Positions)"}
            {modal.kind === "cancel_all" && "Confirm Cancel All Open Orders"}
            {modal.kind === "resume" && "Confirm Resume Trading"}
            {modal.kind === "unlock" && "Confirm Unlock Trading (OS Device Auth)"}
          </strong>
          {modal.kind === "flatten" && (
            <>
              <div className="alert warn">
                Flattening halts new entries, cancels conflicting exits first, and closes open positions.
              </div>
              <label className="row" style={{ fontSize: 12 }}>
                <input
                  type="checkbox"
                  checked={flattenAll}
                  onChange={(e) => {
                    setFlattenAll(e.target.checked);
                    if (e.target.checked) setSymbolsInput("");
                  }}
                />
                Flatten ALL open positions
              </label>
              {!flattenAll && (
                <div className="field">
                  <label>Selected symbols (comma-separated, e.g. NSE:INFY, NFO:NIFTY...)</label>
                  <input
                    aria-label="Flatten symbols"
                    value={symbolsInput}
                    onChange={(e) => setSymbolsInput(e.target.value)}
                  />
                </div>
              )}
              <div className="field">
                <label>Bounded limits for stale feeds (optional, e.g. NSE:INFY=1490.00)</label>
                <input
                  aria-label="Flatten bounded limits"
                  value={limitsInput}
                  onChange={(e) => setLimitsInput(e.target.value)}
                />
              </div>
            </>
          )}
          <div className="field">
            <label>
              Audit note {modal.kind === "resume" || modal.kind === "unlock" || limitsInput.trim() ? "(required)" : "(optional)"}
            </label>
            <input
              aria-label="Modal audit note"
              value={note}
              onChange={(e) => setNote(e.target.value)}
              placeholder="Reason..."
            />
          </div>
          {error && <div className="alert err" role="alert">{error}</div>}
          <div className="row" style={{ justifyContent: "flex-end" }}>
            <button type="button" onClick={close}>Cancel</button>
            <button
              type="button"
              className={modal.kind === "flatten" || modal.kind === "cancel_all" ? "btn-halt" : "btn-primary"}
              disabled={busy || !ws.envReady}
              onClick={() => {
                if (modal.kind === "flatten") void submitFlatten();
                if (modal.kind === "cancel_all") void submitCancelAll();
                if (modal.kind === "resume") void submitResume();
                if (modal.kind === "unlock") void submitUnlock();
              }}
            >
              {modal.kind === "flatten"
                ? flattenBtnLabel
                : modal.kind === "cancel_all"
                  ? "Confirm Cancel All"
                  : modal.kind === "resume"
                    ? "Confirm Resume"
                    : "Authenticate & Unlock"}
            </button>
          </div>
        </div>
      </div>
      {haltDialog}
    </>
  );
}
