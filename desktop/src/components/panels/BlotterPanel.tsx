import { useEffect, useRef, useState } from "react";
import { formatMoney, formatPrice, formatSignedPnl } from "../../services/format";
import { useModifyReservations } from "../../state/modifyReservations";
import { useWorkspace } from "../../state/workspaceStore";
import {
  describeOrderState,
  isModifiable,
  normalizeOrderState,
  type FundsWireResponse,
  type HoldingWireRow,
  type OrderWireRow,
  type PositionWireRow,
} from "../../types/ipc";
import { ModifyOrderForm } from "./ModifyOrderForm";

type Tab = "orders" | "positions" | "holdings" | "funds";
type LoadState = "loading" | "ok" | "stale" | "error";

interface TabStatus {
  state: LoadState;
  error: string | null;
}

const INITIAL_TAB_STATUS: Record<Tab, TabStatus> = {
  orders: { state: "loading", error: null },
  positions: { state: "loading", error: null },
  holdings: { state: "loading", error: null },
  funds: { state: "loading", error: null },
};

/**
 * Tabbed Orders, Positions (`POS-1`), Holdings (`POS-5`), and Funds (`POS-6`) blotter.
 * Tracks load state PER TAB and ignores superseded responses across tab/account switches.
 */
export function BlotterPanel() {
  const ws = useWorkspace();
  const [tab, setTab] = useState<Tab>("orders");
  const [tabStatus, setTabStatus] = useState<Record<Tab, TabStatus>>(INITIAL_TAB_STATUS);
  const [lastSuccessByTab, setLastSuccessByTab] = useState<Partial<Record<Tab, number>>>({});
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const loadSeqRef = useRef(0);
  const inFlightRef = useRef(false);
  const [orders, setOrders] = useState<OrderWireRow[]>([]);
  const [positions, setPositions] = useState<{ net: PositionWireRow[]; unsupported: number; loaded: boolean }>({
    net: [], unsupported: 0, loaded: false,
  });
  const [holdings, setHoldings] = useState<{ rows: HoldingWireRow[]; unsupported: number; loaded: boolean }>({
    rows: [], unsupported: 0, loaded: false,
  });
  const [funds, setFunds] = useState<FundsWireResponse | null>(null);
  const [actionMsg, setActionMsg] = useState<{ tone: "ok" | "warn" | "err"; text: string } | null>(null);
  const [modifyingId, setModifyingId] = useState<string | null>(null);
  const [sendingModify, setSendingModify] = useState(false);
  const reservations = useModifyReservations(ws.client, ws.env.account_id, ws.mode);

  useEffect(() => {
    const id = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, []);

  const setStatus = (target: Tab, state: LoadState, error: string | null) =>
    setTabStatus((prev) => ({ ...prev, [target]: { state, error } }));

  const load = async (targetTab: Tab = tab, force = false) => {
    if (!ws.envReady || !ws.env.account_id) return;
    if (!force && inFlightRef.current) return;
    inFlightRef.current = true;
    const seq = ++loadSeqRef.current;
    const scope = { account_id: ws.env.account_id, mode: ws.mode };
    try {
      if (targetTab === "orders") {
        const r = await ws.client.call<{ orders?: OrderWireRow[] }>({
          op: "order_list", ...scope, open_only: false, limit: 100,
        });
        if (seq !== loadSeqRef.current) return;
        if (r.ok && r.data?.orders) {
          setOrders(r.data.orders);
          setStatus("orders", "ok", null);
          setLastSuccessByTab((prev) => ({ ...prev, orders: Date.now() }));
        } else {
          setStatus("orders", orders.length > 0 ? "stale" : "error", r.error?.message || "Failed to fetch orders");
        }
      } else if (targetTab === "positions") {
        const r = await ws.client.call<{ net?: PositionWireRow[]; unsupported_count?: number }>({
          op: "positions", ...scope,
        });
        if (seq !== loadSeqRef.current) return;
        if (r.ok && r.data) {
          setPositions({ net: r.data.net || [], unsupported: r.data.unsupported_count || 0, loaded: true });
          setStatus("positions", "ok", null);
          setLastSuccessByTab((prev) => ({ ...prev, positions: Date.now() }));
        } else {
          setStatus("positions", positions.loaded ? "stale" : "error", r.error?.message || "Failed to fetch positions");
        }
      } else if (targetTab === "holdings") {
        const r = await ws.client.call<{ holdings?: HoldingWireRow[]; unsupported_count?: number }>({
          op: "holdings", ...scope,
        });
        if (seq !== loadSeqRef.current) return;
        if (r.ok && r.data) {
          setHoldings({ rows: r.data.holdings || [], unsupported: r.data.unsupported_count || 0, loaded: true });
          setStatus("holdings", "ok", null);
          setLastSuccessByTab((prev) => ({ ...prev, holdings: Date.now() }));
        } else {
          setStatus("holdings", holdings.loaded ? "stale" : "error", r.error?.message || "Failed to fetch holdings");
        }
      } else {
        const r = await ws.client.call<FundsWireResponse>({ op: "funds", ...scope });
        if (seq !== loadSeqRef.current) return;
        if (r.ok && r.data) {
          setFunds(r.data);
          setStatus("funds", "ok", null);
          setLastSuccessByTab((prev) => ({ ...prev, funds: Date.now() }));
        } else {
          setStatus("funds", funds ? "stale" : "error", r.error?.message || "Failed to fetch funds");
        }
      }
    } finally {
      if (seq === loadSeqRef.current) {
        inFlightRef.current = false;
      }
    }
  };

  useEffect(() => {
    // Clear cached rows and per-tab status whenever account or mode changes.
    loadSeqRef.current += 1;
    inFlightRef.current = false;
    setOrders([]);
    setPositions({ net: [], unsupported: 0, loaded: false });
    setHoldings({ rows: [], unsupported: 0, loaded: false });
    setFunds(null);
    setTabStatus(INITIAL_TAB_STATUS);
    setLastSuccessByTab({});
    setActionMsg(null);
    setModifyingId(null);
  }, [ws.env.account_id, ws.mode]);

  useEffect(() => {
    // Single refresh in flight per scope; schedule next AFTER settlement.
    let active = true;
    let timer: number | undefined;
    inFlightRef.current = false;

    const tick = async () => {
      await load(tab, true);
      if (!active) return;
      timer = window.setTimeout(() => void tick(), 3000);
    };
    void tick();
    return () => {
      active = false;
      loadSeqRef.current += 1;
      inFlightRef.current = false;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [ws.client, ws.envReady, ws.env.account_id, ws.mode, tab]);

  const cancelOrder = async (internalId: string) => {
    const resp = await ws.client.call({
      op: "order_cancel",
      account_id: ws.env.account_id,
      mode: ws.mode,
      internal_id: internalId,
      reason: "Operator cancel from desktop blotter",
      confirm: true,
    });
    setActionMsg({
      tone: resp.ok ? "ok" : "err",
      text: resp.ok ? `Cancel sent for ${internalId}` : `[exit ${resp.exit_code}] ${resp.error?.message || "Cancel failed"}`,
    });
    await load("orders");
  };

  const { state: rawLoadState, error: loadError } = tabStatus[tab];
  const lastOk = lastSuccessByTab[tab];
  const agedStale = lastOk !== undefined && nowMs - lastOk > 10_000;
  const loadState: LoadState = agedStale && rawLoadState === "ok" ? "stale" : rawLoadState;
  const modifying = orders.find((o) => o.internal_id === modifyingId);
  const equity = funds?.margins?.equity ?? null;

  return (
    <>
      <div className="tabs">
        {(["orders", "positions", "holdings", "funds"] as Tab[]).map((t) => (
          <button key={t} type="button" className={`btn-xs tab ${tab === t ? "active" : ""}`} onClick={() => setTab(t)}>
            {t.toUpperCase()}
          </button>
        ))}
        <div className="top-spacer" />
        <button type="button" className="btn-xs" onClick={() => void load(tab, true)}>Refresh</button>
      </div>

      {(loadError || agedStale) && (
        <div className={`alert ${loadState === "stale" ? "warn" : "err"}`} role="alert">
          {loadError
            ? `${loadState === "stale" ? "STALE DATA — " : "UNAVAILABLE — "}${loadError}`
            : `STALE DATA — no ${tab} update in 10s+ (daemon may be slow or unreachable).`}
        </div>
      )}
      {actionMsg && (
        <div className={`alert ${actionMsg.tone}`} role={actionMsg.tone === "ok" ? "status" : "alert"}>
          {actionMsg.text}
        </div>
      )}

      {/* Shown on every tab, so the outcome of a change being sent is never lost by switching. */}
      {modifying && (
        <ModifyOrderForm
          key={modifying.internal_id}
          order={modifying}
          reservations={reservations}
          onClose={() => setModifyingId(null)}
          onSending={setSendingModify}
          onDone={(result) => {
            setModifyingId(null);
            setActionMsg(result);
            void load("orders", true);
          }}
        />
      )}
      {tab === "orders" && (
        <table className="grid-table">
          <thead>
            <tr><th>Symbol</th><th>Side</th><th>Prod</th><th>Type</th><th className="num">Qty/Filled</th><th className="num">Price</th><th>State</th><th /></tr>
          </thead>
          <tbody>
            {loadState === "loading" && orders.length === 0 ? (
              <tr><td colSpan={8} className="muted">Loading orders…</td></tr>
            ) : orders.length === 0 ? (
              <tr><td colSpan={8} className="muted">{loadState === "error" ? "Orders unavailable" : "No orders yet"}</td></tr>
            ) : orders.map((o) => {
              const st = normalizeOrderState(o.state);
              // Once the order has ended, an unsettled modify can no longer matter.
              const reserved = st.isCancellable ? reservations.find(o.internal_id) : undefined;
              const modifyUnknown = reserved !== undefined && !reserved.in_flight;
              return (
                <tr key={o.internal_id}>
                  <td className="mono">{o.exchange}:{o.tradingsymbol}</td>
                  <td>{o.side}</td>
                  <td>{o.product}</td>
                  <td>{o.order_type}</td>
                  <td className="num mono">{o.quantity}/{o.filled_quantity}</td>
                  <td className="num mono">{formatPrice(o.price)}</td>
                  <td className="wrap">
                    <span className={`badge ${st.isUnknown ? "err" : ""}`}>{describeOrderState(o)}</span>
                    {modifyUnknown && (
                      <span className="badge err">Modify outcome unknown</span>
                    )}
                    {o.reject_reason_plain && <span className="muted"> {o.reject_reason_plain}</span>}
                  </td>
                  <td>
                    {(isModifiable(o) || modifyUnknown) && (
                      <button
                        type="button"
                        className="btn-xs"
                        disabled={sendingModify}
                        aria-label={`Modify ${o.tradingsymbol} order`}
                        onClick={() => {
                          setActionMsg(null);
                          setModifyingId(o.internal_id);
                        }}
                      >
                        {modifyUnknown ? "Resolve" : "Modify"}
                      </button>
                    )}{" "}
                    {st.isCancellable && (
                      <button type="button" className="btn-xs btn-warn" onClick={() => void cancelOrder(o.internal_id)}>
                        Cancel
                      </button>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      {tab === "positions" && (
        <>
          {positions.unsupported > 0 && (
            <div className="alert warn" role="alert">
              INCOMPLETE COVERAGE: {positions.unsupported} unsupported broker position row(s) omitted (MTF/CO).
            </div>
          )}
          <table className="grid-table">
            <thead>
              <tr><th>Symbol</th><th>Prod</th><th className="num">Net Qty</th><th className="num">Avg</th><th className="num">LTP</th><th className="num">Total P&amp;L</th></tr>
            </thead>
            <tbody>
              {!positions.loaded ? (
                <tr><td colSpan={6} className="muted">{loadState === "error" ? "Positions unavailable" : "Loading positions…"}</td></tr>
              ) : positions.net.length === 0 ? (
                <tr>
                  <td colSpan={6} className="muted">
                    {positions.unsupported > 0
                      ? "No supported positions (see warning above)"
                      : loadState === "ok"
                        ? "Flat — no open positions"
                        : "Positions stale — verify connection"}
                  </td>
                </tr>
              ) : positions.net.map((p, i) => {
                const pnl = formatSignedPnl(p.total_pnl);
                return (
                  <tr key={i}>
                    <td className="mono">{p.exchange}:{p.tradingsymbol}</td>
                    <td>{p.product}</td>
                    <td className="num mono">{p.quantity}</td>
                    <td className="num mono">{formatMoney(p.average_price)}</td>
                    <td className="num mono">{formatPrice(p.last_price)}</td>
                    <td className={`num mono tone-${pnl.tone}`}>{pnl.text}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </>
      )}

      {tab === "holdings" && (
        <>
          {holdings.unsupported > 0 && (
            <div className="alert warn">INCOMPLETE COVERAGE: {holdings.unsupported} unsupported holding row(s).</div>
          )}
          <table className="grid-table">
            <thead>
              <tr><th>Symbol</th><th className="num">Qty</th><th className="num">Pledged</th><th className="num">Avg Cost</th><th className="num">LTP</th><th className="num">P&amp;L</th></tr>
            </thead>
            <tbody>
              {!holdings.loaded ? (
                <tr><td colSpan={6} className="muted">{loadState === "error" ? "Holdings unavailable" : "Loading holdings…"}</td></tr>
              ) : holdings.rows.length === 0 ? (
                <tr><td colSpan={6} className="muted">No holdings</td></tr>
              ) : holdings.rows.map((h, i) => {
                const pnl = formatSignedPnl(h.pnl);
                return (
                  <tr key={i}>
                    <td className="mono">{h.tradingsymbol}</td>
                    <td className="num mono">{h.quantity}</td>
                    <td className="num mono">{h.pledged_quantity}</td>
                    <td className="num mono">{formatMoney(h.average_price)}</td>
                    <td className="num mono">{formatPrice(h.last_price)}</td>
                    <td className={`num mono tone-${pnl.tone}`}>{pnl.text}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </>
      )}

      {tab === "funds" && (
        <div className="kv-grid">
          <div className="kv-card"><div className="k">Available Cash</div><div className="v mono">{formatMoney(equity?.available_cash)}</div></div>
          <div className="kv-card"><div className="k">Collateral</div><div className="v mono">{formatMoney(equity?.collateral)}</div></div>
          <div className="kv-card"><div className="k">Used Margin</div><div className="v mono">{formatMoney(equity?.used_margin)}</div></div>
          <div className="kv-card"><div className="k">Net Available</div><div className="v mono">{formatMoney(equity?.net_available)}</div></div>
        </div>
      )}
    </>
  );
}
