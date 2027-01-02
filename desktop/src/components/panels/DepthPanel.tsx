import { useEffect, useState } from "react";
import { decimalChange, formatIst, formatMoney, formatSignedPnl } from "../../services/format";
import { useWorkspace } from "../../state/workspaceStore";
import type { QuoteSnapshot } from "../../types/ipc";
import type { LinkGroup } from "../../types/workspace";

/**
 * 5-level BID/ASK depth ladder (`MKT-4`) & stale-price banner (`MKT-5`).
 * Only renders and enables level clicks for a quote matching the CURRENT symbol (`C1-14`, `X1-7`).
 */
export function DepthPanel({ linkGroup }: { linkGroup: LinkGroup }) {
  const ws = useWorkspace();
  const sym = ws.linkSymbols[linkGroup];
  const [quote, setQuote] = useState<QuoteSnapshot | null>(null);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    // Immediately clear stale previous-symbol ladder on symbol switch (`C1-14`, `X1-7`).
    setQuote(null);
    setErr(null);
    let active = true;
    const poll = async () => {
      const resp = await ws.client.call<QuoteSnapshot>({
        op: "quote_get",
        exchange: sym.exchange,
        tradingsymbol: sym.tradingsymbol,
        include_depth: true,
      });
      if (!active) return;
      if (resp.ok && resp.data && resp.data.exchange === sym.exchange && resp.data.tradingsymbol === sym.tradingsymbol) {
        setQuote(resp.data);
        setErr(null);
      } else {
        setQuote(null);
        setErr(resp.error?.message || "No quote available");
      }
    };
    void poll();
    const id = window.setInterval(() => void poll(), 1500);
    return () => {
      active = false;
      window.clearInterval(id);
    };
  }, [ws.client, sym.exchange, sym.tradingsymbol]);

  const matchesCurrent =
    quote !== null && quote.exchange === sym.exchange && quote.tradingsymbol === sym.tradingsymbol;

  const fillPrice = (price: string, side: "Buy" | "Sell") => {
    if (!matchesCurrent || !quote) return;
    // Prefill strictly from the QUOTE's own exchange & symbol (`C1-14`, `X1-7`).
    ws.openOrFocusTicket({
      exchange: quote.exchange,
      tradingsymbol: quote.tradingsymbol,
      side,
      quantity: "1",
      orderType: "Limit",
      price,
      triggerPrice: "",
      product: quote.exchange === "NSE" || quote.exchange === "BSE" ? "CNC" : "NRML",
      validity: "Day",
      nonce: Date.now(),
    });
  };

  const changeFmt = formatSignedPnl(matchesCurrent && quote ? decimalChange(quote.last_price, quote.close) : null);
  const isStale = matchesCurrent && quote && quote.freshness !== "Fresh" && quote.freshness !== "MarketClosed";

  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <strong className="mono">{sym.exchange}:{sym.tradingsymbol}</strong>
        {matchesCurrent && quote && (
          <span className={`badge ${isStale ? "warn" : "ok"}`}>{quote.freshness}</span>
        )}
      </div>

      {isStale && quote && (
        <div className="alert warn" role="alert">
          STALE / UNCERTAIN PRICE ({quote.freshness}) — Market &amp; automated orders are blocked by RSK-10.
        </div>
      )}
      {err && <div className="alert warn">{err}</div>}

      {matchesCurrent && quote && (
        <>
          <div className="kv-grid">
            <div className="kv-card"><div className="k">LTP</div><div className="v mono">{formatMoney(quote.last_price)}</div></div>
            <div className="kv-card"><div className="k">Change</div><div className={`v mono tone-${changeFmt.tone}`}>{changeFmt.text}</div></div>
            <div className="kv-card"><div className="k">OHLC</div><div className="v mono">{quote.open ?? "—"} / {quote.high ?? "—"} / {quote.low ?? "—"} / {quote.close ?? "—"}</div></div>
            <div className="kv-card"><div className="k">Vol / OI</div><div className="v mono">{quote.volume_traded ?? "—"} / {quote.oi ?? "—"}</div></div>
          </div>

          <div className="depth-grid">
            <div>
              <div className="muted" style={{ marginBottom: 3 }}>BID (Click to fill SELL)</div>
              <table className="grid-table">
                <thead><tr><th>Orders</th><th className="num">Qty</th><th className="num">Price</th></tr></thead>
                <tbody>
                  {quote.depth_buy && quote.depth_buy.length > 0 ? (
                    quote.depth_buy.map((lvl, i) => (
                      <tr key={i} className="clickable" onClick={() => fillPrice(lvl.price, "Sell")}>
                        <td className="mono">{lvl.orders}</td>
                        <td className="num mono">{lvl.quantity}</td>
                        <td className="num mono tone-pos">{lvl.price}</td>
                      </tr>
                    ))
                  ) : (
                    <tr><td colSpan={3} className="muted">No bid depth</td></tr>
                  )}
                </tbody>
              </table>
            </div>
            <div>
              <div className="muted" style={{ marginBottom: 3 }}>ASK (Click to fill BUY)</div>
              <table className="grid-table">
                <thead><tr><th>Price</th><th className="num">Qty</th><th className="num">Orders</th></tr></thead>
                <tbody>
                  {quote.depth_sell && quote.depth_sell.length > 0 ? (
                    quote.depth_sell.map((lvl, i) => (
                      <tr key={i} className="clickable" onClick={() => fillPrice(lvl.price, "Buy")}>
                        <td className="mono tone-neg">{lvl.price}</td>
                        <td className="num mono">{lvl.quantity}</td>
                        <td className="num mono">{lvl.orders}</td>
                      </tr>
                    ))
                  ) : (
                    <tr><td colSpan={3} className="muted">No ask depth</td></tr>
                  )}
                </tbody>
              </table>
            </div>
          </div>
          <div className="muted mono" style={{ fontSize: 10 }}>Last update: {formatIst(quote.received_utc)}</div>
        </>
      )}
    </>
  );
}
