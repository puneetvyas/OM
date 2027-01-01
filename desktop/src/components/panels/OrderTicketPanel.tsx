import { useEffect, useMemo, useRef, useState } from "react";
import { isPositiveDecimalString, validProductsForExchange } from "../../services/format";
import { useWorkspace } from "../../state/workspaceStore";
import {
  EXIT_CODES,
  type Exchange,
  type MarketProtection,
  type OrderType,
  type PlaceOrderParams,
  type Product,
  type Side,
} from "../../types/ipc";
import type { LinkGroup } from "../../types/workspace";

/** How often a ticket blocked by another window re-reads the native reservation. */
const OTHER_DISPATCH_REFRESH_MS = 1000;

/**
 * Strictly preview-first Order Ticket (`ORD-1..3`, `CLI-1..2`, `CLI-6`, `C1-2`, `C1-3`, `C2-1`):
 * - EVERY draft/scope edit bumps `previewSeqRef` and clears any stored preview (even if reverted!).
 * - Keeps `request_id` on exit 7 or pre-send error; rotates `request_id` on definite refusal (2/3/4/5) or success.
 * - Exit-7 latch is durable per account across windows and restarts via `WorkspaceProvider`.
 */
export function OrderTicketPanel({ linkGroup }: { linkGroup: LinkGroup }) {
  const ws = useWorkspace();
  const linked = ws.linkSymbols[linkGroup];

  const [exchange, setExchange] = useState<Exchange>(linked.exchange);
  const [symbol, setSymbol] = useState(linked.tradingsymbol);
  const [side, setSide] = useState<Side>("Buy");
  const [product, setProduct] = useState<Product>(validProductsForExchange(linked.exchange)[0]);
  const [orderType, setOrderType] = useState<OrderType>("Limit");
  const [validityKind, setValidityKind] = useState<"Day" | "Ioc" | "Ttl">("Day");
  const [ttlMinutes, setTtlMinutes] = useState("5");
  const [quantity, setQuantity] = useState("1");
  const [price, setPrice] = useState("");
  const [triggerPrice, setTriggerPrice] = useState("");
  const [protectionPct, setProtectionPct] = useState("Auto");
  const [confirmWarnings, setConfirmWarnings] = useState(false);
  const [overrideNote, setOverrideNote] = useState("");
  const [requestId, setRequestId] = useState<string>(() => crypto.randomUUID());

  const [previewedKey, setPreviewedKey] = useState<string | null>(null);
  const [previewedParams, setPreviewedParams] = useState<PlaceOrderParams | null>(null);
  const [previewResult, setPreviewResult] = useState<Record<string, unknown> | null>(null);
  const [errorMsg, setErrorMsg] = useState<{ text: string; isUnknown: boolean } | null>(null);
  const [successMsg, setSuccessMsg] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [confirmInFlight, setConfirmInFlight] = useState(false);
  const previewSeqRef = useRef(0);
  const prevLinkedRef = useRef({ exchange: linked.exchange, tradingsymbol: linked.tradingsymbol });

  useEffect(() => {
    const prev = prevLinkedRef.current;
    // Keep the previous scope while confirm is in flight so a link change is applied once
    // the pending confirm aborts, instead of being swallowed (`X13-1`).
    if (!confirmInFlight) {
      prevLinkedRef.current = { exchange: linked.exchange, tradingsymbol: linked.tradingsymbol };
    }
    // Never change ticket draft while Confirm is in flight or latched (`C3-1`, `C1-3`).
    if (confirmInFlight || ws.activeUnknownLatch !== null) {
      return;
    }
    // Ignore initial mount and same-symbol link events so popout `ticketPrefill` is never wiped (`X1-14`).
    if (prev.exchange === linked.exchange && prev.tradingsymbol === linked.tradingsymbol) {
      return;
    }
    if (exchange === linked.exchange && symbol.trim().toUpperCase() === linked.tradingsymbol) {
      return;
    }
    setExchange(linked.exchange);
    setSymbol(linked.tradingsymbol);
    setPrice("");
    setTriggerPrice("");
    const allowed = validProductsForExchange(linked.exchange);
    if (!allowed.includes(product)) setProduct(allowed[0]);
    setRequestId(crypto.randomUUID());
  }, [linked.exchange, linked.tradingsymbol, confirmInFlight, ws.activeUnknownLatch]);

  useEffect(() => {
    if (!ws.ticketPrefill) return;
    const p = ws.ticketPrefill;
    setExchange(p.exchange);
    setSymbol(p.tradingsymbol);
    setSide(p.side);
    setQuantity(p.quantity);
    setOrderType(p.orderType);
    setPrice(p.price);
    setTriggerPrice(p.triggerPrice);
    setProduct(p.product);
    if (p.validity === "Day") setValidityKind("Day");
    else if (p.validity === "Ioc") setValidityKind("Ioc");
    else {
      setValidityKind("Ttl");
      setTtlMinutes(String(p.validity.TtlMinutes));
    }
    setErrorMsg(null);
    setRequestId(crypto.randomUUID());
  }, [ws.ticketPrefill]);

  const allowedProducts = validProductsForExchange(exchange);
  const needsPrice = orderType === "Limit" || orderType === "StopLossLimit";
  const needsTrigger = orderType === "StopLossLimit" || orderType === "StopLossMarket";
  const needsProtection = orderType === "Market" || orderType === "StopLossMarket";

  const currentDraftKey = useMemo(
    () =>
      JSON.stringify({
        account_id: ws.env.account_id,
        mode: ws.mode,
        exchange,
        symbol: symbol.trim().toUpperCase(),
        side,
        product,
        orderType,
        validityKind,
        ttlMinutes: validityKind === "Ttl" ? ttlMinutes.trim() : "",
        quantity: quantity.trim(),
        price: needsPrice ? price.trim() : "",
        triggerPrice: needsTrigger ? triggerPrice.trim() : "",
        protectionPct: needsProtection ? protectionPct.trim() : "",
        confirmWarnings,
        overrideNote: confirmWarnings ? overrideNote.trim() : "",
      }),
    [
      ws.env.account_id,
      ws.mode,
      exchange,
      symbol,
      side,
      product,
      orderType,
      validityKind,
      ttlMinutes,
      quantity,
      needsPrice,
      price,
      needsTrigger,
      triggerPrice,
      needsProtection,
      protectionPct,
      confirmWarnings,
      overrideNote,
    ],
  );

  const isPreviewFresh = previewedKey !== null && previewedKey === currentDraftKey && previewedParams !== null;
  const draftKeyRef = useRef(currentDraftKey);
  const previewedKeyRef = useRef(previewedKey);
  const previewedParamsRef = useRef(previewedParams);
  draftKeyRef.current = currentDraftKey;
  previewedKeyRef.current = previewedKey;
  previewedParamsRef.current = previewedParams;
  const ticketMountedRef = useRef(true);
  const linkedScopeRef = useRef({ exchange: linked.exchange, tradingsymbol: linked.tradingsymbol });
  linkedScopeRef.current = { exchange: linked.exchange, tradingsymbol: linked.tradingsymbol };
  useEffect(() => {
    ticketMountedRef.current = true;
    return () => {
      ticketMountedRef.current = false;
    };
  }, []);
  const activeLatch = ws.activeUnknownLatch;
  const isLatched = activeLatch !== null;
  const refreshNativeOrderLatch = ws.refreshNativeOrderLatch;

  // An observer of someone else's dispatch must notice a crashed owner without remounting.
  useEffect(() => {
    const blockedByOtherDispatch = activeLatch?.status === "in_flight" && !confirmInFlight;
    if (!blockedByOtherDispatch) return;
    let stopped = false;
    const tick = () => {
      if (!stopped) void refreshNativeOrderLatch();
    };
    const timer = window.setInterval(tick, OTHER_DISPATCH_REFRESH_MS);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [activeLatch?.status, activeLatch?.requestId, confirmInFlight, refreshNativeOrderLatch]);
  const prevDraftKeyRef = useRef(currentDraftKey);

  // Invalidate stored preview AND any in-flight preview reply on EVERY draft/scope change,
  // even if the operator edits a field and reverts it back (`C1-2`). Never clear `confirmInFlight`
  // or rotate `request_id` while a Confirm is in flight or latched (`C3-1`, `C1-3`).
  useEffect(() => {
    if (prevDraftKeyRef.current === currentDraftKey) return;
    prevDraftKeyRef.current = currentDraftKey;
    if (confirmInFlight || isLatched) return;
    previewSeqRef.current += 1;
    setPreviewedKey(null);
    setPreviewedParams(null);
    setPreviewResult(null);
    setBusy(false);
    setRequestId(crypto.randomUUID());
  }, [currentDraftKey, confirmInFlight, isLatched]);

  const buildParams = (confirm: boolean): PlaceOrderParams | { error: string } => {
    if (!ws.envReady || !ws.env.account_id) return { error: "Account not resolved yet" };
    if (!symbol.trim()) return { error: "Symbol is required" };
    if (!/^[1-9]\d*$/.test(quantity.trim())) return { error: "Quantity must be a positive integer" };
    if (needsPrice && !isPositiveDecimalString(price)) return { error: "Enter a valid positive decimal limit price" };
    if (needsTrigger && !isPositiveDecimalString(triggerPrice)) return { error: "Enter a valid positive decimal trigger price" };

    let validity: PlaceOrderParams["validity"] = "Day";
    if (validityKind === "Ioc") validity = "Ioc";
    else if (validityKind === "Ttl") {
      if (!/^[1-9]\d*$/.test(ttlMinutes.trim()) || Number(ttlMinutes.trim()) > 1440) {
        return { error: "TTL minutes must be an integer between 1 and 1440" };
      }
      validity = { TtlMinutes: Number(ttlMinutes.trim()) };
    }

    let marketProtection: MarketProtection | null = null;
    if (needsProtection) {
      if (protectionPct.trim().toLowerCase() === "auto") marketProtection = "Auto";
      else if (isPositiveDecimalString(protectionPct)) marketProtection = { Percent: protectionPct.trim() };
      else return { error: "Market protection must be 'Auto' or a positive percentage (never 0)" };
    }

    return {
      account_id: ws.env.account_id,
      mode: ws.mode,
      exchange,
      tradingsymbol: symbol.trim().toUpperCase(),
      side,
      product,
      order_type: orderType,
      validity,
      quantity: Number(quantity.trim()),
      price: needsPrice ? price.trim() : null,
      trigger_price: needsTrigger ? triggerPrice.trim() : null,
      planned_stop_price: null,
      market_protection: marketProtection,
      role: "Entry",
      request_id: requestId,
      confirm,
      confirm_warnings: confirmWarnings,
      override_note: overrideNote.trim() || null,
    };
  };

  const runPreview = async () => {
    setErrorMsg(null);
    setSuccessMsg(null);
    const built = buildParams(false);
    if ("error" in built) {
      setErrorMsg({ text: built.error, isUnknown: false });
      return;
    }
    const seq = ++previewSeqRef.current;
    const keySnapshot = currentDraftKey;
    setBusy(true);
    try {
      const resp = await ws.client.call<Record<string, unknown>>({ op: "order_place", ...built });
      if (seq !== previewSeqRef.current) return;
      if (!resp.ok) {
        setPreviewedKey(null);
        setPreviewedParams(null);
        setPreviewResult(null);
        setErrorMsg({ text: `[exit ${resp.exit_code}] ${resp.error?.message || "Preview refused"}`, isUnknown: false });
        return;
      }
      setPreviewedKey(keySnapshot);
      setPreviewedParams(built);
      setPreviewResult(resp.data || {});
    } finally {
      if (seq === previewSeqRef.current) setBusy(false);
    }
  };

  const runConfirm = async () => {
    if (!isPreviewFresh || !previewedParams || isLatched || confirmInFlight) return;
    setErrorMsg(null);
    setSuccessMsg(null);
    // A typed symbol may differ from the link group. Refuse only if the link itself changes after this click.
    const linkedAtClick = {
      exchange: linkedScopeRef.current.exchange,
      tradingsymbol: linkedScopeRef.current.tradingsymbol,
    };
    // Lock the ticket before registration resolves. A later edit must not ride the click's preview.
    setConfirmInFlight(true);
    try {
      await ws.awaitWindowRegistration();
    } catch (err) {
      if (!ticketMountedRef.current) return;
      setConfirmInFlight(false);
      setErrorMsg({
        text: `Could not register this window (${err instanceof Error ? err.message : String(err)}); order NOT sent.`,
        isUnknown: true,
      });
      return;
    }
    // The click's ticket may have unmounted, or the linked symbol may have changed without a draft edit.
    if (!ticketMountedRef.current) return;
    const params = previewedParamsRef.current;
    if (!params || previewedKeyRef.current == null || previewedKeyRef.current !== draftKeyRef.current) {
      setConfirmInFlight(false);
      setErrorMsg({
        text: "Preview changed while registering this window; order NOT sent.",
        isUnknown: false,
      });
      return;
    }
    const linkedNow = linkedScopeRef.current;
    if (linkedNow.exchange !== linkedAtClick.exchange || linkedNow.tradingsymbol !== linkedAtClick.tradingsymbol) {
      setConfirmInFlight(false);
      setErrorMsg({
        text: "Linked symbol changed while registering this window; order NOT sent.",
        isUnknown: false,
      });
      return;
    }
    const reqId = params.request_id || requestId;
    const summary = `${params.side} ${params.quantity} ${params.exchange}:${params.tradingsymbol}`;
    // Atomically acquire durable per-account reservation BEFORE dispatch; refuse send if acquisition fails (`C1-3`, `C4-1`).
    const acquired = ws.tryAcquireUnknownLatch({
      requestId: reqId,
      summary,
      latchedUtc: new Date().toISOString(),
      status: "in_flight",
    });
    if (!acquired.ok) {
      setConfirmInFlight(false);
      setErrorMsg({ text: acquired.error, isUnknown: true });
      return;
    }
    try {
      const resp = await ws.client.call<Record<string, unknown>>({
        op: "order_place",
        ...params,
        confirm: true,
      });
      if (!resp.ok) {
        const isUnknown = resp.exit_code === EXIT_CODES.UNKNOWN_ORDER;
        if (isUnknown) {
          // ALWAYS latch exit-7 outcomes even if another window overwrote or cleared localStorage (`C1-3`).
          ws.forceLatchUnknownOrder({
            requestId: reqId,
            summary,
            latchedUtc: new Date().toISOString(),
            status: "unknown",
          });
        } else if (
          resp.error?.code === "ORDER_DISPATCH_IN_FLIGHT" ||
          resp.error?.code === "ORDER_LATCH_STORE_ERROR"
        ) {
          // Replace rejected optimistic latch with authoritative native holder without touching unrelated locks (`X6-1`, `C6-1`).
          await ws.reconcileRejectedLatch(reqId);
        } else {
          ws.noteDispatchSettled(reqId, "refused");
          const cleared = await ws.clearUnknownLatch(reqId);
          if (cleared.ok && resp.exit_code !== EXIT_CODES.INFRA_ERROR) {
            // Definite refusal (2/3/4/5): rotate request_id so retries start a fresh intent (`C2-1`).
            setRequestId(crypto.randomUUID());
          }
          const outcome = `[exit ${resp.exit_code}] ${resp.error?.message || "Order refused"}`;
          setPreviewedKey(null);
          setPreviewedParams(null);
          setPreviewResult(null);
          setErrorMsg({
            text: cleared.ok ? outcome : `${outcome} — ${cleared.error || "Failed to clear native order latch"}`,
            isUnknown: !cleared.ok,
          });
          if (!cleared.ok) await ws.refreshNativeOrderLatch();
          return;
        }
        setPreviewedKey(null);
        setPreviewedParams(null);
        setPreviewResult(null);
        setErrorMsg({
          text: isUnknown
            ? `UNKNOWN ORDER STATE (exit 7, request_id=${reqId}): ${resp.error?.message || "Reply lost"} — DO NOT resend. Check Orders / Reconcile.`
            : `[exit ${resp.exit_code}] ${resp.error?.message || "Order refused"}`,
          isUnknown,
        });
        return;
      }
      ws.noteDispatchSettled(reqId, "accepted");
      const cleared = await ws.clearUnknownLatch(reqId);
      // The daemon already accepted the order. Report that and drop the used preview even if
      // cleanup fails; a remaining reservation keeps the ticket blocked until a native read agrees.
      setPreviewedKey(null);
      setPreviewedParams(null);
      setPreviewResult(null);
      setSuccessMsg(
        `Order submitted (${ws.mode}): ${summary} (req=${reqId})`,
      );
      setRequestId(crypto.randomUUID());
      if (!cleared.ok) {
        setErrorMsg({
          text: cleared.error || "Failed to clear native order latch",
          isUnknown: true,
        });
        await ws.refreshNativeOrderLatch();
      }
      void ws.refreshHeaderStatus();
    } finally {
      setConfirmInFlight(false);
    }
  };

  const startNewOrderAfterLatch = async () => {
    if (!activeLatch) return;
    const res = await ws.clearUnknownLatch(activeLatch.requestId);
    if (!res.ok) {
      setErrorMsg({ text: res.error || "Failed to clear native order latch", isUnknown: true });
      return;
    }
    setQuantity("1");
    setPrice("");
    setTriggerPrice("");
    setConfirmWarnings(false);
    setOverrideNote("");
    setRequestId(crypto.randomUUID());
    setPreviewedKey(null);
    setPreviewedParams(null);
    setPreviewResult(null);
    setErrorMsg(null);
  };

  const fieldsLocked = confirmInFlight || isLatched;

  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span className={`mode-pill ${ws.mode === "Live" ? "live" : "paper"}`}>{ws.mode}</span>
        <div className="row">
          <button type="button" disabled={fieldsLocked} className={`btn-xs ${side === "Buy" ? "btn-buy" : ""}`} onClick={() => setSide("Buy")}>BUY</button>
          <button type="button" disabled={fieldsLocked} className={`btn-xs ${side === "Sell" ? "btn-sell" : ""}`} onClick={() => setSide("Sell")}>SELL</button>
        </div>
      </div>

      <fieldset disabled={fieldsLocked} style={{ border: 0, padding: 0, margin: 0, display: "flex", flexDirection: "column", gap: 6 }}>
      <div className="row">
        <div className="field" style={{ maxWidth: 80 }}>
          <label>Exchange</label>
          <select aria-label="Order exchange" value={exchange} onChange={(e) => setExchange(e.target.value as Exchange)}>
            <option value="NSE">NSE</option><option value="BSE">BSE</option>
            <option value="NFO">NFO</option><option value="BFO">BFO</option>
            <option value="CDS">CDS</option><option value="MCX">MCX</option>
          </select>
        </div>
        <div className="field">
          <label>Symbol</label>
          <input aria-label="Order symbol" className="mono" value={symbol} onChange={(e) => setSymbol(e.target.value.toUpperCase())} />
        </div>
      </div>

      <div className="row">
        <div className="field">
          <label>Product</label>
          <select aria-label="Order product" value={product} onChange={(e) => setProduct(e.target.value as Product)}>
            {allowedProducts.map((p) => <option key={p} value={p}>{p}</option>)}
          </select>
        </div>
        <div className="field">
          <label>Type</label>
          <select aria-label="Order type" value={orderType} onChange={(e) => setOrderType(e.target.value as OrderType)}>
            <option value="Market">Market</option>
            <option value="Limit">Limit</option>
            <option value="StopLossLimit">SL-Limit</option>
            <option value="StopLossMarket">SL-Market</option>
          </select>
        </div>
        <div className="field">
          <label>Validity</label>
          <select aria-label="Order validity" value={validityKind} onChange={(e) => setValidityKind(e.target.value as "Day" | "Ioc" | "Ttl")}>
            <option value="Day">DAY</option>
            <option value="Ioc">IOC</option>
            <option value="Ttl">TTL (min)</option>
          </select>
        </div>
        {validityKind === "Ttl" && (
          <div className="field" style={{ maxWidth: 68 }}>
            <label>TTL Min</label>
            <input aria-label="TTL minutes" className="mono" value={ttlMinutes} onChange={(e) => setTtlMinutes(e.target.value)} />
          </div>
        )}
      </div>

      <div className="row">
        <div className="field">
          <label>Qty</label>
          <input aria-label="Order quantity" className="mono" value={quantity} onChange={(e) => setQuantity(e.target.value)} />
        </div>
        {needsPrice && (
          <div className="field">
            <label>Price</label>
            <input aria-label="Order price" className="mono" value={price} onChange={(e) => setPrice(e.target.value)} placeholder="1500.00" />
          </div>
        )}
        {needsTrigger && (
          <div className="field">
            <label>Trigger</label>
            <input aria-label="Order trigger" className="mono" value={triggerPrice} onChange={(e) => setTriggerPrice(e.target.value)} placeholder="1490.00" />
          </div>
        )}
        {needsProtection && (
          <div className="field">
            <label>Protection</label>
            <input aria-label="Market protection" className="mono" value={protectionPct} onChange={(e) => setProtectionPct(e.target.value)} placeholder="Auto or %" />
          </div>
        )}
      </div>

      <label className="row" style={{ fontSize: 11 }}>
        <input type="checkbox" checked={confirmWarnings} onChange={(e) => setConfirmWarnings(e.target.checked)} />
        Confirm warnings (if flagged by Risk Gate)
      </label>
      {confirmWarnings && (
        <input placeholder="Warning override note" value={overrideNote} onChange={(e) => setOverrideNote(e.target.value)} />
      )}
      </fieldset>

      {isLatched && activeLatch && (() => {
        // Never use wall-clock timeouts to unlock a live dispatch (`X7-1`): native OS lease decides.
        const otherWindowLive = activeLatch.status === "in_flight" && !confirmInFlight;
        const canClear = !confirmInFlight && activeLatch.status !== "in_flight";
        return (
          <div className="alert err" role="alert">
            <strong>
              {confirmInFlight
                ? "CONFIRM IN FLIGHT — WAITING FOR OUTCOME"
                : otherWindowLive
                  ? "DISPATCH IN PROGRESS IN ANOTHER WINDOW"
                  : activeLatch.status === "abandoned"
                    ? "TICKET LATCHED — UNRESOLVED DISPATCH"
                    : "TICKET LATCHED — UNKNOWN OUTCOME"}
            </strong>{" "}
            ({activeLatch.summary}, request_id:{" "}
            <span className="mono">{activeLatch.requestId}</span>). Check Orders or Reconcile before starting a new order.
            {canClear && (
              <div style={{ marginTop: 4 }}>
                <button type="button" className="btn-xs" onClick={startNewOrderAfterLatch}>
                  I checked Orders — Clear Latch &amp; Start New Order
                </button>
              </div>
            )}
          </div>
        );
      })()}

      {errorMsg && (
        <div className={`alert ${errorMsg.isUnknown ? "err" : "warn"}`} role="alert">
          <strong>{errorMsg.text}</strong>
        </div>
      )}
      {successMsg && <div className="alert ok">{successMsg}</div>}
      {isPreviewFresh && previewResult && (
        <pre className="alert ok mono" style={{ fontSize: 10, margin: 0, maxHeight: 110, overflow: "auto" }}>
          {JSON.stringify(previewResult, null, 2)}
        </pre>
      )}

      <div className="row">
        <button type="button" disabled={busy || confirmInFlight || !ws.envReady || isLatched} onClick={() => void runPreview()} style={{ flex: 1 }}>
          Preview (Dry-Run)
        </button>
        <button
          type="button"
          className={side === "Buy" ? "btn-buy" : "btn-sell"}
          disabled={busy || confirmInFlight || !ws.envReady || !isPreviewFresh || isLatched}
          onClick={() => void runConfirm()}
          style={{ flex: 1 }}
        >
          Confirm {side.toUpperCase()}
        </button>
      </div>
    </>
  );
}
