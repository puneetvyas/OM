import { useEffect, useState } from "react";
import { formatIst, formatMoney } from "../../services/format";
import { useWorkspace } from "../../state/workspaceStore";
import type { CandleInterval, CandleRecord } from "../../types/ipc";
import type { LinkGroup } from "../../types/workspace";

/**
 * Lightweight OHLCV history preview panel (`ADR-27` gap awareness).
 * Upgraded to the full interactive 42+ indicator charting engine in Phase `1E-2`.
 */
export function ChartSlotPanel({ linkGroup }: { linkGroup: LinkGroup }) {
  const ws = useWorkspace();
  const sym = ws.linkSymbols[linkGroup];
  const [interval, setInterval] = useState<CandleInterval>("Minute1");
  const [candles, setCandles] = useState<CandleRecord[]>([]);

  useEffect(() => {
    if (!sym.instrumentToken) {
      setCandles([]);
      return;
    }
    let active = true;
    const load = async () => {
      const to = new Date();
      const from = new Date(to.getTime() - 6 * 3600 * 1000);
      const r = await ws.client.call<{ candles?: CandleRecord[] }>({
        op: "history_candles",
        instrument_token: sym.instrumentToken!,
        interval,
        from_utc: from.toISOString(),
        to_utc: to.toISOString(),
        limit: 50,
        include_incomplete: true,
      });
      if (active && r.ok && r.data?.candles) setCandles(r.data.candles);
    };
    void load();
    return () => {
      active = false;
    };
  }, [ws.client, sym.instrumentToken, interval]);

  return (
    <>
      <div className="row" style={{ justifyContent: "space-between" }}>
        <span className="mono">
          <strong>{sym.exchange}:{sym.tradingsymbol}</strong>{" "}
          <span className="muted">(Full charting arrives in Phase 1E-2)</span>
        </span>
        <select aria-label="Candle interval" value={interval} onChange={(e) => setInterval(e.target.value as CandleInterval)}>
          <option value="Minute1">1m</option>
          <option value="Minute5">5m</option>
          <option value="Minute15">15m</option>
          <option value="Hour1">1h</option>
          <option value="Day1">1d</option>
        </select>
      </div>
      <table className="grid-table">
        <thead>
          <tr><th>Time (IST)</th><th className="num">O</th><th className="num">H</th><th className="num">L</th><th className="num">C</th><th className="num">Vol</th><th>Flag</th></tr>
        </thead>
        <tbody>
          {candles.length === 0 ? (
            <tr><td colSpan={7} className="muted">No candle history loaded for this symbol yet</td></tr>
          ) : candles.map((c, i) => (
            <tr key={i}>
              <td className="mono">{formatIst(c.interval_start_utc)}</td>
              <td className="num mono">{formatMoney(c.open)}</td>
              <td className="num mono">{formatMoney(c.high)}</td>
              <td className="num mono">{formatMoney(c.low)}</td>
              <td className="num mono">{formatMoney(c.close)}</td>
              <td className="num mono">{c.volume}</td>
              <td>{c.is_complete ? <span className="badge ok">OK</span> : <span className="badge warn">Gap</span>}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}
